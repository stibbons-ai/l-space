//! GENA subscriptions. Bodies only wake readers: delayed notifications cannot apply old
//! transport or topology to a newer Handoff. SIDs and URLs are never logged.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use super::{EXPIRY, Shared, route_to};
use crate::Notification;

const SERVICES: [&str; 2] = [
    "/MediaRenderer/AVTransport/Event",
    "/ZoneGroupTopology/Event",
];
const RETRY: Duration = Duration::from_secs(5);
/// The soonest a failed attempt for a live lease is retried: a lease with less than twice
/// this left gets no retry under its SID, so failures can't spin as it nears expiry.
const MIN_RETRY: Duration = Duration::from_millis(10);
const MAX_ATTEMPTS: usize = 32;

/// The source-identifying values a notification may carry: `ZoneGroupState` or
/// `AVTransportURI`, and `CurrentTrackURI`. Each is tracked on its own; one a partial
/// LastChange omits keeps its last value.
type Values = [Option<String>; 2];

struct Subscription {
    sid: String,
    sequence: Option<u32>,
    expires: Option<Instant>,
    value: Values,
}

impl std::fmt::Debug for Subscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("sequence", &self.sequence)
            .field("expires", &self.expires)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub(super) struct Events {
    subscriptions: Mutex<BTreeMap<(SocketAddr, &'static str), Subscription>>,
    pub(super) changed: watch::Sender<u64>,
}

impl Events {
    fn wake(&self) {
        self.changed
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    pub(super) fn notify(&self, sid: &str, seq: u32, body: &str, now: Instant) -> Notification {
        if body.len() > crate::MAX_BODY {
            tracing::debug!("oversized Sonos notification");
            return Notification::Malformed;
        }
        let Ok(document) = crate::xml::parse(body) else {
            tracing::debug!("malformed Sonos notification XML");
            return Notification::Malformed;
        };
        if !document
            .root_element()
            .has_tag_name(("urn:schemas-upnp-org:event-1-0", "propertyset"))
        {
            return Notification::Malformed;
        }
        let mut subscriptions = self
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(subscription) = subscriptions
            .values_mut()
            .find(|entry| entry.sid == sid && entry.expires.is_none_or(|expires| expires > now))
        else {
            tracing::debug!("Sonos notification for unknown or expired subscription");
            return Notification::UnknownSubscription;
        };
        if subscription.sequence.is_some_and(|previous| {
            let distance = seq.wrapping_sub(previous);
            distance == 0 || distance >= (1 << 31)
        }) {
            tracing::debug!("duplicate or backward Sonos notification acknowledged");
            return Notification::Ignored;
        }
        subscription.sequence = Some(seq);
        let mut changed = false;
        for (known, told) in subscription.value.iter_mut().zip(event_value(&document)) {
            if told.is_some() && *known != told {
                changed = true;
                *known = told;
            }
        }
        drop(subscriptions);
        if changed {
            self.wake();
        }
        Notification::Accepted
    }
}

/// Ignore volume, position and transport-only notifications, not a time window. A source
/// change concurrent with a Bridge control still changes its URI and wakes reconciliation.
fn event_value(document: &roxmltree::Document<'_>) -> Values {
    if let Some(topology) = document
        .descendants()
        .find(|node| node.has_tag_name("ZoneGroupState"))
    {
        return [topology.text().map(str::to_owned), None];
    }
    let Some(change) = document
        .descendants()
        .find(|node| node.has_tag_name("LastChange"))
        .and_then(|node| node.text())
        .and_then(|change| crate::xml::parse(change).ok())
    else {
        return [None, None];
    };
    let Some(instance) = change
        .descendants()
        .find(|node| node.has_tag_name("InstanceID") && node.attribute("val") == Some("0"))
    else {
        return [None, None];
    };
    ["AVTransportURI", "CurrentTrackURI"].map(|name| {
        instance
            .children()
            .find(|node| node.has_tag_name(name))?
            .attribute("val")
            .map(str::to_owned)
    })
}

/// An infinite grant has neither an expiration nor a renewal deadline.
fn grant(headers: &reqwest::header::HeaderMap) -> Result<(String, Option<Duration>), &'static str> {
    let sid = headers
        .get("SID")
        .ok_or("missing SID")?
        .to_str()
        .map_err(|_| "invalid SID")?;
    if sid.is_empty() || sid.len() > 256 {
        return Err("invalid SID");
    }
    let timeout = headers
        .get("TIMEOUT")
        .ok_or("missing TIMEOUT")?
        .to_str()
        .map_err(|_| "invalid TIMEOUT")?;
    let lifetime = if timeout.eq_ignore_ascii_case("Second-infinite") {
        None
    } else {
        let seconds = timeout
            .strip_prefix("Second-")
            .ok_or("invalid TIMEOUT")?
            .parse::<u32>()
            .map_err(|_| "invalid TIMEOUT")?;
        if seconds == 0 {
            return Err("zero TIMEOUT");
        }
        Some(Duration::from_secs(u64::from(seconds)))
    };
    Ok((sid.to_owned(), lifetime))
}

pub(super) async fn run(shared: Arc<Shared>, listen: SocketAddr, clock: Arc<dyn clock::Clock>) {
    let mut searched = shared.searched.subscribe();
    let mut attempts = tokio::task::JoinSet::new();
    let mut running = BTreeMap::<_, (tokio::task::AbortHandle, Option<Instant>)>::new();
    let mut due = BTreeMap::new();
    let mut ready = Vec::new();
    loop {
        let now = clock.now();
        let players: BTreeSet<_> = shared
            .known()
            .players
            .values()
            .filter(|player| shared.clock.now().saturating_duration_since(player.seen) < EXPIRY)
            .map(|player| player.addr)
            .collect();
        shared
            .events
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(addr, _), _| players.contains(addr));
        due.retain(|(addr, _), _| players.contains(addr));
        for addr in players {
            for path in SERVICES {
                due.entry((addr, path)).or_insert(Some(now));
            }
        }
        // Renew the earliest expiring live leases first. At the limit, a live lease whose
        // renewal is due cancels one attempt without a live lease (never granted, or expired,
        // also while running) or for a later-expiring one; an attempt for an earlier-expiring
        // live lease is never cancelled and can delay it by one request timeout. Only a live
        // lease renews by SID ([`subscribe`]), so only it keeps renewal priority.
        let live = |expires: Option<Instant>| expires.filter(|expires| *expires > now);
        ready.clear();
        {
            let subscriptions = shared
                .events
                .subscriptions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            ready.extend(
                due.iter()
                    .filter(|(key, at)| {
                        at.is_some_and(|at| at <= now) && !running.contains_key(*key)
                    })
                    .map(|(key, at)| {
                        let expires = live(subscriptions.get(key).and_then(|lease| lease.expires));
                        (expires.is_none(), expires, at.expect("due deadline"), *key)
                    }),
            );
        }
        ready.sort_unstable();
        let first = ready.first().and_then(|(_, expires, _, _)| *expires);
        let leases = running.iter().map(|(key, (_, deadline))| (*key, *deadline));
        let (victim, admitted) = admit(first, leases, attempts.len(), now);
        if let Some(victim) = victim {
            running[&victim].0.abort();
        }
        for (_, expires, _, key) in ready.iter().copied().take(admitted) {
            let shared = Arc::clone(&shared);
            let clock = Arc::clone(&clock);
            let handle = attempts.spawn(async move {
                let next = subscribe(&shared, listen, clock.as_ref(), key.0, key.1).await;
                (key, next)
            });
            running.insert(key, (handle, expires));
        }
        // A running attempt whose lease lapses becomes preemptible: wake for that too.
        let next = due
            .iter()
            .filter(|(key, _)| !running.contains_key(*key))
            .filter_map(|(_, at)| *at)
            .filter(|at| attempts.len() < MAX_ATTEMPTS || *at > now)
            .chain(running.values().filter_map(|(_, deadline)| live(*deadline)))
            .min()
            .unwrap_or(now + RETRY);
        tokio::select! {
            result = searched.changed() => { if result.is_err() { return; } }
            result = attempts.join_next(), if !attempts.is_empty() => {
                let (key, next) = match result.expect("subscription attempt exists") {
                    Ok(completed) => completed,
                    Err(error) => {
                        let (key, expires) = running.iter()
                            .find(|(_, (handle, _))| handle.id() == error.id())
                            .map(|(key, (_, expires))| (*key, *expires))
                            .expect("running subscription attempt");
                        if !error.is_cancelled() {
                            tracing::error!(service = key.1, "Sonos subscription attempt panicked; retrying");
                        }
                        // A preempted renewal retries within what is left of its live lease.
                        let now = clock.now();
                        (key, Some(now + retry_within(expires, now)))
                    }
                };
                running.remove(&key);
                if let Some(at) = due.get_mut(&key) {
                    *at = next;
                }
            }
            // Every `next` is in the future; spacing comes from the schedules themselves
            // ([`retry_within`], renewal at half a lease), so no floor here can push a live
            // lease's retry past its expiry.
            () = clock.sleep_until(next) => {}
        }
    }
}

/// What a scheduling pass may do with `in_flight` attempts running, `running` (key, lease
/// expiry) among them, the earliest due attempt renewing a live lease expiring at `first`
/// (if it does): the attempt to cancel, and how many due attempts may start. A cancelled
/// attempt holds its slot until it is joined, so starts never take the pool past
/// [`MAX_ATTEMPTS`]. Only a full pool cancels, and only one without a live lease, else the
/// latest-expiring one that expires after `first`.
fn admit<K: Copy>(
    first: Option<Instant>,
    running: impl Iterator<Item = (K, Option<Instant>)>,
    in_flight: usize,
    now: Instant,
) -> (Option<K>, usize) {
    let admitted = MAX_ATTEMPTS.saturating_sub(in_flight);
    let victim = first.filter(|_| admitted == 0).and_then(|first| {
        running
            .map(|(key, deadline)| (key, deadline.filter(|deadline| *deadline > now)))
            .filter(|(_, deadline)| deadline.is_none_or(|deadline| deadline > first))
            .max_by_key(|(_, deadline)| (deadline.is_none(), *deadline))
            .map(|(key, _)| key)
    });
    (victim, admitted)
}

/// One bounded request for an endpoint; `run` keeps one per endpoint and owns the JoinSet
/// whose drop cancels them.
async fn subscribe(
    shared: &Shared,
    listen: SocketAddr,
    clock: &dyn clock::Clock,
    addr: SocketAddr,
    path: &'static str,
) -> Option<Instant> {
    let sid = {
        let subscriptions = shared
            .events
            .subscriptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        subscriptions
            .get(&(addr, path))
            .filter(|subscription| {
                subscription
                    .expires
                    .is_none_or(|expires| expires > clock.now())
            })
            .map(|subscription| subscription.sid.clone())
    };
    // Renewal uses only the SID; callback routing is needed for a new lease.
    let mut request = shared
        .http
        .request(
            reqwest::Method::from_bytes(b"SUBSCRIBE").expect("SUBSCRIBE is a method"),
            format!("http://{addr}{path}"),
        )
        .header("TIMEOUT", "Second-300");
    if let Some(sid) = &sid {
        request = request.header("SID", sid);
    } else {
        let host = if listen.ip().is_unspecified() {
            match route_to(addr.ip()) {
                Ok(host) => host,
                Err(_) => {
                    tracing::warn!(%addr, "cannot route a Sonos event callback");
                    return Some(clock.now() + RETRY);
                }
            }
        } else {
            listen.ip()
        };
        request = request.header("NT", "upnp:event").header(
            "CALLBACK",
            format!(
                "<http://{}/sonos/events>",
                SocketAddr::new(host, listen.port())
            ),
        );
    }
    // Count connection/response time against the granted lifetime too.
    let began = clock.now();
    let mut invalid_sid = false;
    let mut status = None;
    let granted = match request.send().await {
        Ok(answer) if answer.status().is_success() => grant(answer.headers()),
        Ok(answer) => {
            invalid_sid = answer.status() == reqwest::StatusCode::PRECONDITION_FAILED;
            status = Some(answer.status().as_u16());
            Err("HTTP status")
        }
        Err(error) => {
            // Never format reqwest's URL-bearing error: callback SIDs and stream
            // capabilities must not enter diagnostics.
            let kind = if error.is_timeout() {
                "timeout"
            } else if error.is_connect() {
                "connect"
            } else {
                "request"
            };
            Err(kind)
        }
    };
    // Discovery may have invalidated this endpoint while its request was in flight: even a
    // granted lease is discarded then.
    if !shared.known().players.values().any(|player| {
        player.addr == addr && shared.clock.now().saturating_duration_since(player.seen) < EXPIRY
    }) {
        return Some(clock.now() + RETRY);
    }
    match granted {
        Ok((new_sid, lifetime)) => {
            let renew = lifetime.map(|lifetime| began + lifetime / 2);
            let expires = lifetime.map(|lifetime| began + lifetime);
            let mut subscriptions = shared
                .events
                .subscriptions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let previous = subscriptions
                .remove(&(addr, path))
                .filter(|previous| previous.sid == new_sid);
            let fresh = previous.is_none();
            let (sequence, value) = previous.map_or((None, Values::default()), |previous| {
                (previous.sequence, previous.value)
            });
            subscriptions.insert(
                (addr, path),
                Subscription {
                    sid: new_sid,
                    sequence,
                    value,
                    expires,
                },
            );
            drop(subscriptions);
            // Covers an initial snapshot delivered before the SUBSCRIBE response.
            if fresh {
                shared.events.wake();
            }
            // At least 100 ms out, but halfway into what is left of a still-live lease (a late
            // short grant) so the renewal keeps its SID; a lapsed one waits the full 100 ms.
            let now = clock.now();
            renew.zip(expires).map(|(at, expires)| {
                let left = expires.saturating_duration_since(now);
                let floor = if left.is_zero() {
                    Duration::from_millis(100)
                } else {
                    Duration::from_millis(100).min(left / 2)
                };
                at.max(now + floor)
            })
        }
        Err(reason) => {
            // Only a publisher's invalid-SID response revokes a still-valid lease. Transient
            // failures keep accepting callbacks and retry within what is left of the lease (at
            // most RETRY), so one prompt failure cannot expire it; without one, at RETRY.
            let mut subscriptions = shared
                .events
                .subscriptions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let now = clock.now();
            let expired = subscriptions
                .get(&(addr, path))
                .is_some_and(|lease| lease.expires.is_some_and(|expiry| expiry <= now));
            let dropped = invalid_sid || expired;
            if dropped {
                subscriptions.remove(&(addr, path));
            }
            let held = subscriptions.get(&(addr, path));
            let lease = if held.is_some() { "retained" } else { "absent" };
            let retry = retry_within(held.and_then(|lease| lease.expires), now);
            let reason = if invalid_sid {
                "invalid SID"
            } else if expired {
                "expired"
            } else {
                reason
            };
            tracing::warn!(
                renewal = sid.is_some(),
                status,
                service = path,
                lease,
                dropped,
                reason,
                "Sonos subscription failed; retrying"
            );
            Some(now + retry)
        }
    }
}

/// How soon to retry an attempt for a lease expiring at `expires`: halfway through what is
/// left of it while live (at most [`RETRY`]), so the retry can still renew it; at [`RETRY`]
/// otherwise, or once that would be sooner than [`MIN_RETRY`].
fn retry_within(expires: Option<Instant>, now: Instant) -> Duration {
    expires
        .filter(|expires| *expires > now)
        .map(|expires| RETRY.min((expires - now) / 2))
        .filter(|retry| *retry >= MIN_RETRY)
        .unwrap_or(RETRY)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><ZoneGroupState>topology</ZoneGroupState></e:property></e:propertyset>"#;

    fn subscribed(now: Instant, sequence: Option<u32>) -> Events {
        let events = Events::default();
        events.subscriptions.lock().unwrap().insert(
            ("127.0.0.1:1400".parse().unwrap(), SERVICES[0]),
            Subscription {
                sid: "uuid:current".to_owned(),
                sequence,
                value: Values::default(),
                expires: Some(now + Duration::from_secs(60)),
            },
        );
        events
    }

    #[test]
    fn subscription_debug_redacts_the_sid_and_stream_capability() {
        let events = subscribed(Instant::now(), None);
        events
            .subscriptions
            .lock()
            .unwrap()
            .values_mut()
            .next()
            .unwrap()
            .value[0] = Some("http://bridge/stream/secret-capability/file.mp3".to_owned());
        let rendered = format!("{events:?}");
        assert!(!rendered.contains("uuid:current"));
        assert!(!rendered.contains("secret-capability"));
    }

    #[test]
    fn callbacks_reject_replays_old_sids_expired_leases_and_untrusted_xml() {
        let now = Instant::now();
        let events = subscribed(now, None);
        let changed = events.changed.subscribe();
        assert_eq!(
            events.notify("uuid:old", 0, BODY, now),
            Notification::UnknownSubscription
        );
        assert_eq!(
            events.notify("uuid:current", 0, "<broken>", now),
            Notification::Malformed
        );
        assert_eq!(
            events.notify("uuid:current", 0, "<propertyset/>", now),
            Notification::Malformed
        );
        assert!(!changed.has_changed().unwrap());
        assert_eq!(
            events.notify("uuid:current", 0, BODY, now),
            Notification::Accepted
        );
        assert_eq!(
            events.notify("uuid:current", 3, BODY, now),
            Notification::Accepted
        );
        let changed = events.changed.subscribe();
        assert_eq!(
            events.notify("uuid:current", 3, BODY, now),
            Notification::Ignored
        );
        assert_eq!(
            events.notify("uuid:current", 2, BODY, now),
            Notification::Ignored
        );
        assert_eq!(
            events.notify("uuid:current", 4, BODY, now + Duration::from_secs(60)),
            Notification::UnknownSubscription
        );
        assert!(!changed.has_changed().unwrap());
    }

    #[test]
    fn callback_sequence_wrap_preserves_forward_order() {
        let now = Instant::now();
        let events = subscribed(now, Some(u32::MAX));
        assert_eq!(
            events.notify("uuid:current", 1, BODY, now),
            Notification::Accepted
        );
        assert_eq!(
            events.notify("uuid:current", u32::MAX, BODY, now),
            Notification::Ignored
        );
    }

    #[test]
    fn transport_controls_are_not_source_changes_but_concurrent_uri_changes_are() {
        let now = Instant::now();
        let events = subscribed(now, None);
        let body = |uri, state| {
            format!(
                r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><LastChange>&lt;Event xmlns="urn:schemas-upnp-org:metadata-1-0/AVT/"&gt;&lt;InstanceID val="0"&gt;&lt;TransportState val="{state}"/&gt;&lt;AVTransportURI val="{uri}"/&gt;&lt;/InstanceID&gt;&lt;/Event&gt;</LastChange></e:property></e:propertyset>"#
            )
        };
        assert_eq!(
            events.notify("uuid:current", 0, &body("old", "PLAYING"), now),
            Notification::Accepted
        );
        let mut changed = events.changed.subscribe();
        assert_eq!(
            events.notify("uuid:current", 1, &body("old", "PAUSED_PLAYBACK"), now),
            Notification::Accepted
        );
        assert!(!changed.has_changed().unwrap());
        assert_eq!(
            events.notify("uuid:current", 2, &body("external", "PLAYING"), now),
            Notification::Accepted
        );
        assert!(changed.has_changed().unwrap());
        changed.borrow_and_update();
        assert_eq!(
            events.notify("uuid:current", 1, &body("old", "PAUSED_PLAYBACK"), now),
            Notification::Ignored
        );
        assert!(!changed.has_changed().unwrap());
    }

    /// A combined LastChange whose selected source is unchanged but whose track changed wakes
    /// reconciliation; a partial one omitting the track keeps the track last told.
    #[test]
    fn a_changed_track_wakes_though_the_selected_source_is_unchanged() {
        let now = Instant::now();
        let events = subscribed(now, None);
        let body = |fields: &str| {
            format!(
                r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><LastChange>&lt;Event xmlns="urn:schemas-upnp-org:metadata-1-0/AVT/"&gt;&lt;InstanceID val="0"&gt;{fields}&lt;/InstanceID&gt;&lt;/Event&gt;</LastChange></e:property></e:propertyset>"#
            )
        };
        let both = |track: &str| {
            body(&format!(
                r#"&lt;AVTransportURI val="x-rincon-queue:RINCON_1#0"/&gt;&lt;CurrentTrackURI val="{track}"/&gt;"#
            ))
        };
        assert_eq!(
            events.notify("uuid:current", 0, &both("http://bridge/old.mp3"), now),
            Notification::Accepted
        );
        let mut changed = events.changed.subscribe();
        // Only the source told, unchanged: the track it omits is kept.
        let source = body(r#"&lt;AVTransportURI val="x-rincon-queue:RINCON_1#0"/&gt;"#);
        assert_eq!(
            events.notify("uuid:current", 1, &source, now),
            Notification::Accepted
        );
        assert!(!changed.has_changed().unwrap());
        assert_eq!(
            events.notify("uuid:current", 2, &both("http://bridge/old.mp3"), now),
            Notification::Accepted
        );
        assert!(!changed.has_changed().unwrap());
        assert_eq!(
            events.notify("uuid:current", 3, &both("http://external/other.mp3"), now),
            Notification::Accepted
        );
        assert!(changed.has_changed().unwrap());
        changed.borrow_and_update();
        // Only the track told, the one last told: nothing changed.
        let track = body(r#"&lt;CurrentTrackURI val="http://external/other.mp3"/&gt;"#);
        assert_eq!(
            events.notify("uuid:current", 4, &track, now),
            Notification::Accepted
        );
        assert!(!changed.has_changed().unwrap());
    }

    /// A failed attempt for a live lease retries halfway through what is left, however
    /// little, down to [`MIN_RETRY`]; below that, and without a live lease, at [`RETRY`].
    #[test]
    fn a_live_lease_is_retried_within_what_is_left_of_it_but_never_spins() {
        let now = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(retry_within(Some(now + ms(70)), now), ms(35));
        assert_eq!(retry_within(Some(now + ms(60_000)), now), RETRY);
        assert_eq!(retry_within(Some(now + ms(20)), now), MIN_RETRY);
        assert_eq!(retry_within(Some(now + ms(19)), now), RETRY);
        assert_eq!(retry_within(Some(now), now), RETRY);
        assert_eq!(retry_within(None, now), RETRY);
    }

    /// A full pool of 32 admits no 33rd attempt, even while it cancels one (that slot is
    /// freed only once the cancelled attempt is joined); a due renewal cancels an attempt
    /// without a live lease first, else the latest-expiring live one after it, and never one
    /// for an earlier-expiring lease.
    #[test]
    fn a_full_pool_admits_nothing_and_never_cancels_an_earlier_expiring_renewal() {
        let now = Instant::now();
        let at = |seconds| Some(now + Duration::from_secs(seconds));
        let earlier: Vec<(usize, Option<Instant>)> = (0..32).map(|key| (key, at(8))).collect();
        // A later-expiring lease's renewal comes due: it cancels nothing, and can't start.
        assert_eq!(admit(at(13), earlier.iter().copied(), 32, now), (None, 0));
        // Nor can an attempt without a live lease.
        assert_eq!(admit(None, earlier.iter().copied(), 32, now), (None, 0));
        // An equally expiring one doesn't either.
        assert_eq!(admit(at(8), earlier.iter().copied(), 32, now), (None, 0));
        // An earlier-expiring one cancels the latest-expiring, still admitting none yet.
        let mut mixed = earlier.clone();
        mixed[3].1 = at(20);
        mixed[5].1 = at(15);
        assert_eq!(admit(at(6), mixed.iter().copied(), 32, now), (Some(3), 0));
        // An attempt without a live lease (never granted, or lapsed) goes first.
        mixed[7].1 = None;
        mixed[9].1 = Some(now);
        let (victim, admitted) = admit(at(6), mixed.iter().copied(), 32, now);
        assert!(matches!(victim, Some(7 | 9)), "{victim:?}");
        assert_eq!(admitted, 0);
        // Below the limit nothing is cancelled and only free slots are admitted.
        assert_eq!(
            admit(at(6), mixed[..30].iter().copied(), 30, now),
            (None, 2)
        );
    }

    #[test]
    fn infinite_grant_keeps_a_live_subscription_without_a_renewal_deadline() {
        let now = Instant::now();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("SID", "uuid:current".parse().unwrap());
        headers.insert("TIMEOUT", "Second-infinite".parse().unwrap());
        let (sid, lifetime) = grant(&headers).unwrap();
        let events = Events::default();
        events.subscriptions.lock().unwrap().insert(
            ("127.0.0.1:1400".parse().unwrap(), SERVICES[0]),
            Subscription {
                sid,
                sequence: None,
                value: Values::default(),
                expires: lifetime.map(|time| now + time),
            },
        );
        assert_eq!(
            events.notify("uuid:current", 0, BODY, now + Duration::from_secs(86400)),
            Notification::Accepted
        );
        headers.insert("TIMEOUT", "Second-0".parse().unwrap());
        assert_eq!(grant(&headers).unwrap_err(), "zero TIMEOUT");
    }
}

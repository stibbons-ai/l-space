//! Real SSDP/HTTP leases: stalled peers, without leases or with lapsed ones, cannot expire a
//! healthy short lease, nor can one transient renewal failure. The callback uses the same
//! `Sonos::notify` boundary as Bridge's /sonos/events route; Bridge's
//! takeover_after_renewal_preserves_own_controls_and_replacement test separately proves those
//! hints end a Handoff after the original lease expires.
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    Router,
    extract::State,
    http::{HeaderMap, StatusCode, Uri},
    routing::any,
};
use sonos::{Notification, Sonos};

#[derive(Clone, Default)]
struct Publisher {
    leases: Arc<Mutex<std::collections::BTreeMap<String, Instant>>>,
    requests: Arc<Mutex<Vec<(Instant, bool)>>>,
}

async fn subscribe(
    State(state): State<Publisher>,
    uri: Uri,
    headers: HeaderMap,
) -> (StatusCode, HeaderMap) {
    let now = Instant::now();
    let sid = format!("uuid:healthy-{}", uri.path().replace('/', "-"));
    let mut leases = state.leases.lock().unwrap();
    let renewing = headers.contains_key("sid");
    state.requests.lock().unwrap().push((now, renewing));
    if renewing && (headers["sid"] != sid || leases.get(&sid).is_none_or(|expires| *expires <= now))
    {
        return (StatusCode::PRECONDITION_FAILED, HeaderMap::new());
    }
    leases.insert(sid.clone(), now + Duration::from_secs(2));
    let mut answer = HeaderMap::new();
    answer.insert("sid", sid.parse().unwrap());
    answer.insert("timeout", "Second-2".parse().unwrap());
    (StatusCode::OK, answer)
}

/// Stalled peers: each request stalls, counted while its handler runs, with its high-water
/// mark in `peak` (and, without a `SID`, in `fresh`), unless `lease` grants each endpoint's
/// first request a 1 s lease (its `SID` renewals then stall while it lapses).
#[derive(Clone, Default)]
struct Stalled {
    in_flight: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    fresh: Arc<AtomicUsize>,
    lease: bool,
    granted: Arc<Mutex<BTreeSet<String>>>,
}

/// Open requests on stalled peers, counted while their handlers run.
struct InFlight(Arc<AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn stalled(
    State(stalled): State<Stalled>,
    uri: Uri,
    headers: HeaderMap,
) -> (StatusCode, HeaderMap) {
    let endpoint = format!("{}{}", headers["host"].to_str().unwrap(), uri.path());
    if stalled.lease && stalled.granted.lock().unwrap().insert(endpoint.clone()) {
        let mut answer = HeaderMap::new();
        answer.insert("sid", format!("uuid:lapsing-{endpoint}").parse().unwrap());
        answer.insert("timeout", "Second-1".parse().unwrap());
        return (StatusCode::OK, answer);
    }
    if !headers.contains_key("sid") {
        stalled.fresh.fetch_add(1, Ordering::SeqCst);
    }
    let open = stalled.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
    stalled.peak.fetch_max(open, Ordering::SeqCst);
    let _open = InFlight(Arc::clone(&stalled.in_flight));
    std::future::pending().await
}

/// Polls `done` every 20 ms for at most 10 seconds.
async fn until(what: &str, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what}"));
}

async fn callback(
    State(upnp): State<Arc<sonos::Upnp>>,
    headers: HeaderMap,
    body: String,
) -> StatusCode {
    match upnp.notify(headers["sid"].to_str().unwrap(), 1, &body) {
        Notification::Accepted => StatusCode::OK,
        _ => StatusCode::PRECONDITION_FAILED,
    }
}

struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn serve(router: Router) -> (std::net::SocketAddr, Server) {
    serve_on("127.0.0.1:0", router).await
}

async fn serve_on(bind: &str, router: Router) -> (std::net::SocketAddr, Server) {
    let listener = tokio::net::TcpListener::bind(bind).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (address, Server(server))
}

/// An SSDP responder on loopback answering each search with every player in `advertised`
/// (UUID, address) as it is then.
async fn ssdp(
    advertised: Arc<Mutex<Vec<(String, std::net::SocketAddr)>>>,
) -> (std::net::SocketAddr, Server) {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let discovery = socket.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut buffer = [0; 4096];
        loop {
            let (_, from) = socket.recv_from(&mut buffer).await.unwrap();
            let peers = advertised.lock().unwrap().clone();
            for (id, address) in peers {
                let response = format!(
                    "HTTP/1.1 200 OK\r\nST: urn:schemas-upnp-org:device:ZonePlayer:1\r\nUSN: uuid:{id}::urn:schemas-upnp-org:device:ZonePlayer:1\r\nLOCATION: http://{address}/xml/device_description.xml\r\n\r\n"
                );
                socket.send_to(response.as_bytes(), from).await.unwrap();
            }
        }
    });
    (discovery, Server(server))
}

#[tokio::test]
async fn stalled_peer_does_not_expire_short_leases_or_disable_source_callbacks() {
    short_leases_with_stalled_peers(1, false).await;
}

#[tokio::test]
async fn saturated_stalled_attempts_yield_to_short_lease_renewals() {
    short_leases_with_stalled_peers(20, false).await;
}

/// 16 peers, two endpoints each, fill all 32 request slots with `SID` renewals that stall past
/// their 1 s leases: lapsed, those attempts must yield to a healthy lease's renewal.
#[tokio::test]
async fn saturated_lapsed_renewals_yield_to_short_lease_renewals() {
    short_leases_with_stalled_peers(16, true).await;
}

/// Healthy leases come first; only then are the stalled peers found, by a second search, so
/// their attempts take as many request slots as they can (all 32 for 16 or more peers)
/// whatever the ports: without leases, or, `leased`, renewing leases that lapse while they
/// stall. Each healthy lease, granted for 2 s and renewed after 1 s, must keep renewing with
/// its SID while those attempts take up to 2 s to time out.
async fn short_leases_with_stalled_peers(stalled_peers: usize, leased: bool) {
    let publisher = Publisher::default();
    let (healthy, _healthy) = serve(
        Router::new()
            .fallback(any(subscribe))
            .with_state(publisher.clone()),
    )
    .await;
    let advertised = Arc::new(Mutex::new(vec![(
        "RINCON_FAKE00000101400".to_owned(),
        healthy,
    )]));
    let stalled_state = Stalled {
        lease: leased,
        ..Stalled::default()
    };
    let in_flight = Arc::clone(&stalled_state.in_flight);
    let mut stalled_peers_found = Vec::new();
    let mut servers = Vec::new();
    for index in 0..stalled_peers {
        let router = Router::new()
            .fallback(any(stalled))
            .with_state(stalled_state.clone());
        let (address, server) = serve(router).await;
        stalled_peers_found.push((format!("RINCON_FAKE{:06}01400", index + 2), address));
        servers.push(server);
    }
    let (discovery, _ssdp) = ssdp(Arc::clone(&advertised)).await;
    // Discovery runs on a manual clock, so the second search comes only when the test says.
    let search_clock = clock::ManualClock::new();
    let upnp = Arc::new(sonos::Upnp::start(
        discovery,
        Arc::new(search_clock.clone()),
    ));
    let (listen, _callback) = serve(
        Router::new()
            .fallback(any(callback))
            .with_state(Arc::clone(&upnp)),
    )
    .await;
    let mut events = upnp.events(listen, Arc::new(clock::SystemClock));
    until("healthy leases were never granted and renewed", || {
        let requests = publisher.requests.lock().unwrap();
        requests.iter().filter(|(_, renewal)| *renewal).count() >= 2
    })
    .await;
    until("discovery never waited for its next search", || {
        search_clock.sleepers() > 0
    })
    .await;
    advertised.lock().unwrap().extend(stalled_peers_found);
    search_clock.advance(sonos::REFRESH);
    let slots = (2 * stalled_peers).min(32);
    until(
        "stalled peers never took every request slot they could",
        || in_flight.load(Ordering::SeqCst) >= slots,
    )
    .await;
    if leased {
        assert_eq!(
            stalled_state.fresh.load(Ordering::SeqCst),
            0,
            "the slots were not all taken by renewals of granted leases"
        );
    }
    let saturated = Instant::now();
    // Every lease granted before saturation has expired 2 s later; a renewal after that
    // shows the leases were renewed in time rather than recreated.
    until("healthy leases were not renewed through saturation", || {
        let requests = publisher.requests.lock().unwrap();
        requests
            .iter()
            .any(|(at, renewal)| *renewal && *at > saturated + Duration::from_secs(2))
    })
    .await;
    // Through 2 s of saturation, stalled attempts never took more than their request slots.
    assert_eq!(stalled_state.peak.load(Ordering::SeqCst), slots);
    let requests = publisher.requests.lock().unwrap().clone();
    assert_eq!(
        requests.iter().filter(|(_, renewal)| !renewal).count(),
        2,
        "leases expired and had to be recreated"
    );
    // A topology (ZoneGroupState) callback after the original grants expired must still be
    // accepted and wake reconciliation, not merely leave a SID in a request header.
    events.borrow_and_update();
    let sid = publisher
        .leases
        .lock()
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    let response = reqwest::Client::new()
        .request(reqwest::Method::from_bytes(b"NOTIFY").unwrap(), format!("http://{listen}/sonos/events"))
        .header("sid", sid)
        .body(r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><ZoneGroupState>topology-change</ZoneGroupState></e:property></e:propertyset>"#)
        .send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(1), events.changed())
        .await
        .unwrap()
        .unwrap();
}

/// A prompt 503 on the first renewal of a 2 s lease leaves about 1 s of it: the retry must
/// come within that, so the same SID keeps delivering past the original expiry.
#[tokio::test]
async fn a_transient_renewal_failure_does_not_expire_a_short_lease() {
    const PATH: &str = "/MediaRenderer/AVTransport/Event";
    let publisher = Publisher::default();
    let failed = Arc::new(AtomicUsize::new(0));
    let fault = Arc::clone(&failed);
    let (player, _player) = serve(
        Router::new()
            .fallback(any(
                move |state: State<Publisher>, uri: Uri, headers: HeaderMap| {
                    let fault = Arc::clone(&fault);
                    async move {
                        if uri.path() == PATH
                            && headers.contains_key("sid")
                            && fault.fetch_add(1, Ordering::SeqCst) == 0
                        {
                            return (StatusCode::SERVICE_UNAVAILABLE, HeaderMap::new());
                        }
                        subscribe(state, uri, headers).await
                    }
                },
            ))
            .with_state(publisher.clone()),
    )
    .await;
    let advertised = vec![("RINCON_FAKE00000101400".to_owned(), player)];
    let (discovery, _ssdp) = ssdp(Arc::new(Mutex::new(advertised))).await;
    let upnp = Arc::new(sonos::Upnp::start(discovery, Arc::new(clock::SystemClock)));
    let (listen, _callback) = serve(
        Router::new()
            .fallback(any(callback))
            .with_state(Arc::clone(&upnp)),
    )
    .await;
    let _events = upnp.events(listen, Arc::new(clock::SystemClock));
    let sid = format!("uuid:healthy-{}", PATH.replace('/', "-"));
    until("transport lease never granted", || {
        publisher.leases.lock().unwrap().contains_key(&sid)
    })
    .await;
    let original_expiry = publisher.leases.lock().unwrap()[&sid];
    until("no 503 on the first transport renewal", || {
        failed.load(Ordering::SeqCst) > 0
    })
    .await;
    assert!(Instant::now() < original_expiry);
    tokio::time::sleep_until((original_expiry + Duration::from_millis(100)).into()).await;
    let response = reqwest::Client::new()
        .request(reqwest::Method::from_bytes(b"NOTIFY").unwrap(), format!("http://{listen}/sonos/events"))
        .header("sid", &sid)
        .body(r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><ZoneGroupState>change</ZoneGroupState></e:property></e:propertyset>"#)
        .send().await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the original SID stopped delivering after one prompt 503"
    );
}

/// Long-lease peers: each endpoint's first request gets an 8 s lease under an SID naming the
/// endpoint; its `SID` renewals are counted in `in_flight` and held until `release` turns
/// true, then granted again and recorded in `renewed`.
#[derive(Clone)]
struct Held {
    in_flight: Arc<AtomicUsize>,
    release: tokio::sync::watch::Receiver<bool>,
    renewed: Arc<Mutex<BTreeSet<String>>>,
}

async fn held(
    State(mut held): State<Held>,
    uri: Uri,
    headers: HeaderMap,
) -> (StatusCode, HeaderMap) {
    let sid = format!("uuid:{}{}", headers["host"].to_str().unwrap(), uri.path());
    if headers.contains_key("sid") {
        held.in_flight.fetch_add(1, Ordering::SeqCst);
        held.release.wait_for(|released| *released).await.unwrap();
        held.renewed.lock().unwrap().insert(sid.clone());
    }
    let mut answer = HeaderMap::new();
    answer.insert("sid", sid.parse().unwrap());
    answer.insert("timeout", "Second-8".parse().unwrap());
    (StatusCode::OK, answer)
}

/// 32 renewals of live 8 s leases fill every request slot; then 2 s leases fall due and
/// preempt two of them, whichever. Once the long-lease publishers answer again, the preempted
/// renewals must come within what is left of their leases (not after the generic retry,
/// past their expiry), so every SID keeps delivering past the original grant.
#[tokio::test]
async fn preempted_live_renewals_retry_within_their_leases() {
    let (release, released) = tokio::sync::watch::channel(false);
    let state = Held {
        in_flight: Arc::default(),
        release: released,
        renewed: Arc::default(),
    };
    let mut peers = vec![];
    let mut servers = vec![];
    for index in 1..=16 {
        let router = Router::new().fallback(any(held)).with_state(state.clone());
        let (address, server) = serve(router).await;
        peers.push((format!("RINCON_FAKE{index:06}01400"), address));
        servers.push(server);
    }
    let paths = [
        "/MediaRenderer/AVTransport/Event",
        "/ZoneGroupTopology/Event",
    ];
    let long: Vec<_> = peers
        .iter()
        .flat_map(|(_, address)| paths.map(|path| format!("uuid:{address}{path}")))
        .collect();
    let short: Vec<_> = paths
        .iter()
        .map(|path| format!("uuid:healthy-{}", path.replace('/', "-")))
        .collect();
    let advertised = Arc::new(Mutex::new(peers));
    let (discovery, _ssdp) = ssdp(Arc::clone(&advertised)).await;
    let search_clock = clock::ManualClock::new();
    let lease_clock = clock::ManualClock::new();
    let upnp = sonos::Upnp::start(discovery, Arc::new(search_clock.clone()));
    let _events = upnp.events(
        "127.0.0.1:3000".parse().unwrap(),
        Arc::new(lease_clock.clone()),
    );
    let body = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"/>"#;
    let live = |sids: &[String], seq| {
        sids.iter()
            .all(|sid| upnp.notify(sid, seq, body) != Notification::UnknownSubscription)
    };
    until("the 32 long leases were not granted", || live(&long, 0)).await;
    until("discovery never waited for its next search", || {
        search_clock.sleepers() > 0
    })
    .await;
    let publisher = Publisher::default();
    let (early, _early) = serve(
        Router::new()
            .fallback(any(subscribe))
            .with_state(publisher.clone()),
    )
    .await;
    // t = 3.5 s: 2 s leases, renewed at 4.5 s, before the long ones expire at 8 s.
    lease_clock.advance(Duration::from_millis(3500));
    advertised
        .lock()
        .unwrap()
        .push(("RINCON_FAKE00001701400".to_owned(), early));
    search_clock.advance(sonos::REFRESH);
    until("the short leases were not granted", || live(&short, 0)).await;
    // t = 4 s: every long lease renews, held.
    lease_clock.advance(Duration::from_millis(500));
    until("32 live renewals did not fill the slots", || {
        state.in_flight.load(Ordering::SeqCst) == 32
    })
    .await;
    // t = 4.5 s: the short leases' renewals preempt two long ones.
    lease_clock.advance(Duration::from_millis(500));
    until(
        "the short leases' renewals did not preempt live renewals",
        || {
            let requests = publisher.requests.lock().unwrap();
            requests.iter().filter(|(_, renewal)| *renewal).count() == 2
        },
    )
    .await;
    release.send(true).unwrap();
    // Time moves on in 100 ms steps, so the short leases keep renewing; first only up to just
    // before the long leases' 8 s, so a preempted renewal retried after the generic 5 s (at
    // 9.5 s) never comes.
    let at = std::cell::Cell::new(Duration::from_millis(4500));
    let step = |until: Duration| {
        if at.get() < until {
            lease_clock.advance(Duration::from_millis(100));
            at.set(at.get() + Duration::from_millis(100));
        }
    };
    until(
        "preempted renewals did not retry within their leases",
        || {
            step(Duration::from_millis(7900));
            state.renewed.lock().unwrap().len() == long.len()
        },
    )
    .await;
    // Past every original grant: the renewed leases still deliver.
    until("time did not pass the original grants", || {
        step(Duration::from_millis(8500));
        at.get() >= Duration::from_millis(8500)
    })
    .await;
    assert!(
        live(&long, 1),
        "a live renewal cancelled by the scheduler expired"
    );
    assert!(live(&short, 1), "the earlier leases were not kept");
}

/// A publisher answering a renewal with 412 (it forgot the SID, still live here) drops that
/// SID: the next request is a fresh subscription with a callback, not another renewal with
/// the rejected SID, and events flow through the new SID.
#[tokio::test]
async fn a_rejected_renewal_resubscribes_with_a_callback() {
    const PATH: &str = "/MediaRenderer/AVTransport/Event";
    // Each transport request's SID header and whether it had a CALLBACK, in order.
    let requests = Arc::new(Mutex::new(Vec::<(Option<String>, bool)>::new()));
    let seen = Arc::clone(&requests);
    let (player, _player) = serve(Router::new().fallback(any(
        move |uri: Uri, headers: HeaderMap| {
            let seen = Arc::clone(&seen);
            async move {
                let renewal = headers
                    .get("sid")
                    .map(|sid| sid.to_str().unwrap().to_owned());
                let mut answer = HeaderMap::new();
                answer.insert("timeout", "Second-2".parse().unwrap());
                if uri.path() != PATH {
                    answer.insert("sid", "uuid:topology".parse().unwrap());
                    return (StatusCode::OK, answer);
                }
                let mut seen = seen.lock().unwrap();
                seen.push((renewal.clone(), headers.contains_key("callback")));
                let renewals = seen.iter().filter(|(sid, _)| sid.is_some()).count();
                if renewal.is_some() && renewals == 1 {
                    return (StatusCode::PRECONDITION_FAILED, HeaderMap::new());
                }
                let fresh = seen.iter().filter(|(sid, _)| sid.is_none()).count();
                let sid = renewal.unwrap_or_else(|| format!("uuid:transport-{fresh}"));
                answer.insert("sid", sid.parse().unwrap());
                (StatusCode::OK, answer)
            }
        },
    )))
    .await;
    let advertised = vec![("RINCON_FAKE00000101400".to_owned(), player)];
    let (discovery, _ssdp) = ssdp(Arc::new(Mutex::new(advertised))).await;
    let upnp = Arc::new(sonos::Upnp::start(discovery, Arc::new(clock::SystemClock)));
    let (listen, _callback) = serve(
        Router::new()
            .fallback(any(callback))
            .with_state(Arc::clone(&upnp)),
    )
    .await;
    let lease_clock = clock::ManualClock::new();
    let mut events = upnp.events(listen, Arc::new(lease_clock.clone()));
    let body = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"/>"#;
    let (rejected, fresh) = ("uuid:transport-1", "uuid:transport-2");
    until("no fresh subscription after the rejected renewal", || {
        // Time moves in small steps, so each retry comes due in turn.
        lease_clock.advance(Duration::from_millis(100));
        upnp.notify(fresh, 0, body) != Notification::UnknownSubscription
    })
    .await;
    let requests = requests.lock().unwrap().clone();
    let rejection = requests
        .iter()
        .position(|(sid, _)| sid.as_deref() == Some(rejected))
        .expect("the first lease was renewed");
    assert!(
        requests[rejection + 1..]
            .iter()
            .all(|(sid, _)| sid.as_deref() != Some(rejected)),
        "the rejected SID was renewed again"
    );
    assert!(
        requests[rejection + 1..]
            .iter()
            .any(|(sid, callback)| sid.is_none() && *callback),
        "no fresh subscription with a callback"
    );
    assert_eq!(
        upnp.notify(rejected, 1, body),
        Notification::UnknownSubscription
    );
    events.borrow_and_update();
    let response = reqwest::Client::new()
        .request(reqwest::Method::from_bytes(b"NOTIFY").unwrap(), format!("http://{listen}/sonos/events"))
        .header("sid", fresh)
        .body(r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><ZoneGroupState>change</ZoneGroupState></e:property></e:propertyset>"#)
        .send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    tokio::time::timeout(Duration::from_secs(1), events.changed())
        .await
        .unwrap()
        .unwrap();
}

/// A 503 on the first renewal of a 2 s lease, 70 ms before it expires, still leaves time for
/// a retry under the same SID: it comes before the expiry (no scheduler floor pushes it past
/// it), and the SID keeps delivering past the original grant.
#[tokio::test]
async fn a_late_transient_renewal_failure_retries_before_the_lease_expires() {
    const PATH: &str = "/MediaRenderer/AVTransport/Event";
    const SID: &str = "uuid:transport";
    let lease_clock = clock::ManualClock::new();
    let start = clock::Clock::now(&lease_clock);
    // Each transport request: when on the lease clock, and whether it renewed by SID.
    let requests = Arc::new(Mutex::new(Vec::<(Duration, bool)>::new()));
    let (release, released) = tokio::sync::watch::channel(false);
    let (seen, time) = (Arc::clone(&requests), lease_clock.clone());
    let (player, _player) = serve(Router::new().fallback(any(
        move |uri: Uri, headers: HeaderMap| {
            let (seen, time, mut released) = (Arc::clone(&seen), time.clone(), released.clone());
            async move {
                let renewal = headers.contains_key("sid");
                let mut answer = HeaderMap::new();
                answer.insert("timeout", "Second-2".parse().unwrap());
                if uri.path() != PATH {
                    answer.insert("sid", "uuid:topology".parse().unwrap());
                    return (StatusCode::OK, answer);
                }
                let first_renewal = {
                    let mut seen = seen.lock().unwrap();
                    seen.push((clock::Clock::now(&time) - start, renewal));
                    renewal && seen.iter().filter(|(_, sid)| *sid).count() == 1
                };
                if first_renewal {
                    released.wait_for(|released| *released).await.unwrap();
                    return (StatusCode::SERVICE_UNAVAILABLE, HeaderMap::new());
                }
                answer.insert("sid", SID.parse().unwrap());
                (StatusCode::OK, answer)
            }
        },
    )))
    .await;
    let advertised = vec![("RINCON_FAKE00000101400".to_owned(), player)];
    let (discovery, _ssdp) = ssdp(Arc::new(Mutex::new(advertised))).await;
    let upnp = sonos::Upnp::start(discovery, Arc::new(clock::SystemClock));
    let _events = upnp.events(
        "127.0.0.1:3000".parse().unwrap(),
        Arc::new(lease_clock.clone()),
    );
    let body = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"/>"#;
    until("the transport lease was never granted", || {
        upnp.notify(SID, 0, body) != Notification::UnknownSubscription
    })
    .await;
    // t = 1 s: the renewal is due, and held.
    lease_clock.advance(Duration::from_secs(1));
    until("the renewal never came", || {
        requests.lock().unwrap().len() == 2
    })
    .await;
    // t = 1.93 s: it fails, 70 ms before the lease expires.
    lease_clock.advance(Duration::from_millis(930));
    release.send(true).unwrap();
    // Time moves in 5 ms steps, but never to the expiry at 2 s.
    let at = std::cell::Cell::new(Duration::from_millis(1930));
    until("no retry came before the lease expired", || {
        if at.get() < Duration::from_millis(1995) {
            lease_clock.advance(Duration::from_millis(5));
            at.set(at.get() + Duration::from_millis(5));
        }
        requests.lock().unwrap().len() == 3
    })
    .await;
    let requests = requests.lock().unwrap().clone();
    assert!(
        requests[2].1 && requests[2].0 < Duration::from_secs(2),
        "the retry was not a renewal before the expiry: {requests:?}"
    );
    // Past the original expiry: the same SID still delivers once the renewal is taken.
    lease_clock.advance(Duration::from_millis(100));
    until("the renewed SID stopped delivering", || {
        upnp.notify(SID, 1, body) != Notification::UnknownSubscription
    })
    .await;
}

/// A `Second-1` grant whose response arrives at 950 ms is still renewed under its SID before
/// it expires at 1 s, not by a fresh SUBSCRIBE after it lapsed.
#[tokio::test]
async fn a_late_successful_short_grant_still_renews_before_expiry() {
    const PATH: &str = "/MediaRenderer/AVTransport/Event";
    const SID: &str = "uuid:transport";
    let lease_clock = clock::ManualClock::new();
    let start = clock::Clock::now(&lease_clock);
    let requests = Arc::new(Mutex::new(Vec::<(Duration, bool)>::new()));
    let (release, released) = tokio::sync::watch::channel(false);
    let (seen, time) = (Arc::clone(&requests), lease_clock.clone());
    let (player, _player) = serve(Router::new().fallback(any(
        move |uri: Uri, headers: HeaderMap| {
            let (seen, time, mut released) = (Arc::clone(&seen), time.clone(), released.clone());
            async move {
                let mut answer = HeaderMap::new();
                if uri.path() != PATH {
                    answer.insert("sid", "uuid:topology".parse().unwrap());
                    answer.insert("timeout", "Second-infinite".parse().unwrap());
                    return (StatusCode::OK, answer);
                }
                let first = {
                    let mut seen = seen.lock().unwrap();
                    seen.push((
                        clock::Clock::now(&time) - start,
                        headers.contains_key("sid"),
                    ));
                    seen.len() == 1
                };
                if first {
                    released.wait_for(|released| *released).await.unwrap();
                }
                answer.insert("sid", SID.parse().unwrap());
                answer.insert("timeout", "Second-1".parse().unwrap());
                (StatusCode::OK, answer)
            }
        },
    )))
    .await;
    let advertised = vec![("RINCON_FAKE00000101400".to_owned(), player)];
    let (discovery, _ssdp) = ssdp(Arc::new(Mutex::new(advertised))).await;
    let upnp = sonos::Upnp::start(discovery, Arc::new(clock::SystemClock));
    let _events = upnp.events(
        "127.0.0.1:3000".parse().unwrap(),
        Arc::new(lease_clock.clone()),
    );
    until("the fresh SUBSCRIBE never came", || {
        requests.lock().unwrap().len() == 1
    })
    .await;
    lease_clock.advance(Duration::from_millis(950));
    release.send(true).unwrap();
    let body = r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"/>"#;
    until("the late grant was never taken", || {
        upnp.notify(SID, 0, body) == Notification::Accepted
    })
    .await;
    // 999 ms: still live; the renewal must already be out.
    lease_clock.advance(Duration::from_millis(49));
    until("no renewal while the lease was live", || {
        requests.lock().unwrap().len() >= 2
    })
    .await;
    let requests = requests.lock().unwrap();
    assert!(
        requests[1].1 && requests[1].0 < Duration::from_secs(1),
        "instead of renewing while live, the client sent: {requests:?}"
    );
}

/// A same-SID renewal keeps the lease's sequence and source values: a replay from before it
/// is still ignored, and an unchanged source told again wakes nothing. A fresh grant whose
/// first notification reached the Bridge before the SUBSCRIBE response (refused then, its
/// SID unknown) wakes reconciliation itself. The callback listener is the wildcard, as
/// deployed: the CALLBACK advertised is the routed address, and a real NOTIFY to it after the
/// grant is accepted and wakes reconciliation.
#[tokio::test]
async fn a_renewal_keeps_sequence_and_values_and_a_fresh_grant_covers_an_early_callback() {
    const PATH: &str = "/MediaRenderer/AVTransport/Event";
    const SID: &str = "uuid:transport";
    let change = |uri: &str| {
        format!(
            r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><LastChange>&lt;Event xmlns="urn:schemas-upnp-org:metadata-1-0/AVT/"&gt;&lt;InstanceID val="0"&gt;&lt;AVTransportURI val="{uri}"/&gt;&lt;/InstanceID&gt;&lt;/Event&gt;</LastChange></e:property></e:propertyset>"#
        )
    };
    let early_body = change("http://bridge/early.mp3");
    // The fresh transport grant waits for `release`, then notifies the callback first, as a
    // publisher may, and records the Bridge's answer, before answering itself.
    let (release, released) = tokio::sync::watch::channel(false);
    let early = Arc::new(Mutex::new(None::<StatusCode>));
    let advertised_callback = Arc::new(Mutex::new(None::<String>));
    let renewals = Arc::new(AtomicUsize::new(0));
    let (notified, renewed, told) = (
        Arc::clone(&early),
        Arc::clone(&renewals),
        Arc::clone(&advertised_callback),
    );
    let (player, _player) = serve(Router::new().fallback(any(
        move |uri: Uri, headers: HeaderMap| {
            let (notified, renewed, told, mut released) = (
                Arc::clone(&notified),
                Arc::clone(&renewed),
                Arc::clone(&told),
                released.clone(),
            );
            let early_body = early_body.clone();
            async move {
                let mut answer = HeaderMap::new();
                answer.insert("timeout", "Second-2".parse().unwrap());
                if uri.path() != PATH {
                    answer.insert("sid", "uuid:topology".parse().unwrap());
                    return (StatusCode::OK, answer);
                }
                if headers.contains_key("sid") {
                    renewed.fetch_add(1, Ordering::SeqCst);
                } else {
                    released.wait_for(|released| *released).await.unwrap();
                    let callback = headers["callback"].to_str().unwrap();
                    *told.lock().unwrap() = Some(callback.to_owned());
                    let callback = &callback[1..callback.len() - 1];
                    let status = reqwest::Client::new()
                        .request(reqwest::Method::from_bytes(b"NOTIFY").unwrap(), callback)
                        .header("sid", SID)
                        .body(early_body)
                        .send()
                        .await
                        .unwrap()
                        .status();
                    *notified.lock().unwrap() = Some(status);
                }
                answer.insert("sid", SID.parse().unwrap());
                (StatusCode::OK, answer)
            }
        },
    )))
    .await;
    let advertised = vec![("RINCON_FAKE00000101400".to_owned(), player)];
    let (discovery, _ssdp) = ssdp(Arc::new(Mutex::new(advertised))).await;
    let upnp = Arc::new(sonos::Upnp::start(discovery, Arc::new(clock::SystemClock)));
    let (listen, _callback) = serve_on(
        "0.0.0.0:0",
        Router::new()
            .fallback(any(callback))
            .with_state(Arc::clone(&upnp)),
    )
    .await;
    assert!(listen.ip().is_unspecified());
    let lease_clock = clock::ManualClock::new();
    let mut events = upnp.events(listen, Arc::new(lease_clock.clone()));
    // The topology lease's own fresh grant wakes first; the transport grant is still held.
    tokio::time::timeout(Duration::from_secs(10), events.changed())
        .await
        .expect("the topology grant never woke reconciliation")
        .unwrap();
    assert!(!events.has_changed().unwrap());
    release.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(10), events.changed())
        .await
        .expect("a fresh grant after an early callback never woke reconciliation")
        .unwrap();
    assert_eq!(
        *early.lock().unwrap(),
        Some(StatusCode::PRECONDITION_FAILED),
        "the early callback was not refused before the grant"
    );
    // The player is on loopback, so the routed CALLBACK host is 127.0.0.1.
    let routed = format!("http://127.0.0.1:{}/sonos/events", listen.port());
    assert_eq!(
        advertised_callback.lock().unwrap().as_deref(),
        Some(format!("<{routed}>").as_str()),
        "the wildcard listener was not advertised as its routed address"
    );
    assert!(!events.has_changed().unwrap());
    let status = reqwest::Client::new()
        .request(reqwest::Method::from_bytes(b"NOTIFY").unwrap(), &routed)
        .header("sid", SID)
        .body(change("http://bridge/confirmed.mp3"))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, StatusCode::OK, "the granted callback was refused");
    assert!(
        events.has_changed().unwrap(),
        "an accepted callback did not wake reconciliation"
    );
    events.borrow_and_update();
    // Sequence 5 tells the old stream.
    let old = change("http://bridge/old.mp3");
    assert_eq!(upnp.notify(SID, 5, &old), Notification::Accepted);
    events.borrow_and_update();
    // t = 1 s: renewed under the same SID; t = 2.5 s: past the original grant.
    lease_clock.advance(Duration::from_secs(1));
    until("the lease was never renewed", || {
        renewals.load(Ordering::SeqCst) == 1
    })
    .await;
    lease_clock.advance(Duration::from_millis(1500));
    let mut replay = Notification::UnknownSubscription;
    until("the renewed lease was never taken", || {
        replay = upnp.notify(SID, 5, &old);
        replay != Notification::UnknownSubscription
    })
    .await;
    assert_eq!(replay, Notification::Ignored, "renewal reset the sequence");
    assert_eq!(upnp.notify(SID, 6, &old), Notification::Accepted);
    assert!(
        !events.has_changed().unwrap(),
        "renewal forgot the source value: an unchanged one woke reconciliation"
    );
    assert_eq!(
        upnp.notify(SID, 7, &change("http://external/other.mp3")),
        Notification::Accepted
    );
    assert!(events.has_changed().unwrap());
}

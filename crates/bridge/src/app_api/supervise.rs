//! Supervision of active Handoffs between App API calls: while a Group plays its Handoff's
//! stream, its Progress is written for the starter about every [`CADENCE`] on the Bridge's
//! clock (not on the ticks that fall among the reads near the end of the Item); when the Group
//! stops at the end of the Item, Progress at the end is written Finished and the Handoff ends.
//!
//! One supervisor runs per active Handoff, from its start until it ends for any reason: played
//! to its end, replaced by a start on its Group ([`Supervisors::start`] replaces it,
//! [`Supervisors::stop`] stops it), its key revoked, or ended otherwise (a supervisor that
//! finds its Handoff gone from the store stops). Supervision is in memory; a restarted Bridge
//! doesn't resume it. A supervisor that panics is logged and forgotten; its Handoff stays,
//! unsupervised.
//!
//! GENA source/topology hints are reconciled with current state, never applied as snapshots.
//! Takeover evidence is a foreign track URL, else, with no track, a foreign selected source,
//! or a healthy topology read showing the Group's membership changed; an empty, failed or
//! incomplete read is none. A foreign source read (by it or a control, refused or not) stays
//! this supervisor's evidence, across later empty or failed reads and reconciliations cut
//! short, until the exact stream is read again (by it or a control); one a control read wakes
//! it to reconcile. A start replacing the Handoff first honors it for the replaced Handoff's
//! final Progress; the new Handoff starts without it. A Takeover attempts final
//! unfinished Progress before ending (never marked Finished by Audiobookshelf itself, as no
//! natural end was seen), or preserves an already-known Finished update without rewriting one
//! already completed. It never controls the new source. If the old stream is gone, its last
//! reliable playing/paused position (or a successful seek's target) is used without
//! extrapolation; failed reads widen the normal cadence-sized accuracy gap. A confirmed
//! regroup is kept for a start that replaces the Handoff first. Once the final attempt was
//! made, only removing this exact stream from the store remains: retried after a storage
//! failure without reading or writing again, and a replacement writes nothing for it.
//!
//! End-of-Item detection assumes a Group stops (`STOPPED`) on the Handoff's stream at the end
//! of a single URL, as `sonos-fake` models it. It never relies on the position a stopped Group
//! tells (real hardware may tell 0 then; unverified): from about [`END_SLACK`] before the
//! expected end the Group is read every [`END_RECHECK`], without asking whom the key acts for
//! first unless a Finished write is pending (a cadence tick among those reads, judged at the
//! tick or at the last sighting if that came after it, is one of them, writing nothing; a
//! visit for a tick judged before them that runs late into them still asks, and writes), and a
//! Group found stopped counts as played to its end only when the position it was last seen
//! playing at, moved on by the time since (at most [`PLAYED_SINCE_MAX`]) and by
//! [`POSITION_GRANULARITY`], reaches the end ([`played_to_end`]). A Group stopped earlier gets
//! nothing written and keeps its Handoff; so may one played to its end whose reads failed for
//! more than about two seconds before it: the time since it was last seen playing then can't
//! tell a natural end from a stop. So, rarely, may one whose last cadence visit before those
//! reads ran late into them: having asked first (up to [`CHECK_TIME`]), its read and write
//! hold the turn up to [`GROUP_TIME`] + [`WRITE_TIME`], so the next read may come that long
//! after its read, past [`PLAYED_SINCE_MAX`]. The Finished write for a Group found at its end
//! is made at once: by the visit that found it when that one asked whom the key acts for
//! first (a cadence visit before the reads near the end began), else by a visit right after
//! it, which asks first. The end is known only with the Item's length: as its Library Server
//! told it at the start, else as the Group first tells it; without either, the Handoff never
//! ends this way.
//!
//! The Finished write at the end is tried at most [`FINISH_TRIES`] times, again at the next
//! cadence tick after one that didn't land (failed, unconfirmed, or the key's user not known),
//! never on an unrelated hint, and each ordinary retry only while the Group is still found
//! stopped on the Handoff's stream, not seen playing there since: found playing or paused there
//! again, the Handoff goes on without it. An empty URI preserves the pending Finished without
//! retrying its write; positive Takeover evidence makes one final attempt before ending. While
//! empty, identity is still checked once per cadence (bounded by [`CHECK_TIME`]). After the
//! last ordinary failure the Handoff ends all the same (logged as an error, Finished lost).
//! A revoked key ends it too. A control that leaves the Group playing drops the ending,
//! under the Group's turn ([`Supervisors::seen`]), and a visit acts only on what is left of it
//! once it holds the turn. A start replacing a Handoff whose Finished write is still pending
//! makes that write itself; one replacing a Handoff whose Group stopped on its stream since
//! the supervisor last read it judges by the same rule, on what the supervisor last saw,
//! whether it was played to its end ([`Supervisors::replaced`]).

use std::collections::HashMap;
use std::ops::ControlFlow::{self, Break, Continue};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use abs::ProgressUpdate;
use api::{Playback, TransportState};
use clock::Clock;
use store::{GroupHandoff, Handoff, Store, StreamId};
use tokio::sync::watch;

use super::{
    Acting, Budget, CONTROL_TURN_TIME, Controls, Turns, Wanted, Wrote, plays_stream, sighting,
    told_length,
};

/// How often a playing Handoff's Progress is written, on the Bridge's clock. A tick that finds
/// the Group playing without having asked whom the key acts for first (it wasn't seen playing
/// before: resumed outside the App, say) has a visit right after it ask and write, unless the
/// reads near the end of the Item have begun by then. A tick falling among those reads (from
/// [`END_SLACK`] before the end, judged at the tick, or at the last sighting when that came
/// after it) neither asks nor writes, so those reads stay about [`END_RECHECK`] apart:
/// Progress there comes from the Finished write at the end, a control, or the next tick once
/// those reads stop (the Item's length was wrong). A visit for a tick judged before those
/// reads that runs late into them still asks and writes. A failed Finished write at the end
/// is tried again on these ticks too: the first retry at the next tick, at most a cadence
/// after the try at the end and at least [`END_RECHECK`] after the start of the visit that
/// made it (which asked and read before trying, so the retry may follow the try almost at
/// once), later ones a cadence apart.
const CADENCE: Duration = Duration::from_secs(30);

/// How long the starter's Library Server may take to tell whom the Handoff's key acts for,
/// before a supervisor takes the Group's turn.
const CHECK_TIME: Duration = Duration::from_secs(3);

/// How long the Group may take to tell what it plays, holding its turn.
const GROUP_TIME: Duration = Duration::from_secs(1);

/// How long a Progress write may take, holding the Group's turn. With [`GROUP_TIME`], a
/// supervisor holds the turn at most 2.5 seconds (plus local storage), under the
/// [`CONTROL_TURN_TIME`] a control waits for it.
const WRITE_TIME: Duration = Duration::from_millis(1500);

/// How far before the expected end of the Item the Group is read every [`END_RECHECK`]. Only
/// when that starts: a Group found stopped counts as played to its end by
/// [`played_to_end`]'s rule alone.
const END_SLACK: Duration = Duration::from_secs(5);

/// The least time between two visits to a Group: how often it is read near the end of the
/// Item, and how soon a visit that learned nothing is made again.
const END_RECHECK: Duration = Duration::from_secs(1);

/// The most time [`played_to_end`] counts as played between the last sighting of a Group
/// playing and finding it stopped. Near the end, a visit with no Finished write pending (one
/// at a cadence tick too) reads the Group without asking the Library Server first, and the
/// time of each sighting is taken just before its read; visits are spaced [`END_RECHECK`]
/// from when each began, so the reads' own time falls within that spacing, and the rest (one
/// more [`GROUP_TIME`]) is slack for the next visit's wait for the Group's turn and for
/// storage. A longer gap, as after a failed or skipped read near the end, counts only this
/// much: the Group may as well have been stopped early in it.
const PLAYED_SINCE_MAX: Duration = END_RECHECK.saturating_add(GROUP_TIME);

/// How far a Group may have played beyond the position it tells: Sonos tells positions in
/// whole seconds (`H:MM:SS`), so one telling 599 may be at 599.9.
const POSITION_GRANULARITY: Duration = Duration::from_secs(1);

/// How often the Finished write at the end of the Item is tried before the Handoff ends
/// without it.
const FINISH_TRIES: u8 = 3;

/// What a supervisor last learned of its Group, on the Bridge's clock: when (`at`), and, if
/// it was playing the Handoff's stream on from a known position, that position then.
#[derive(Debug, Clone, Copy)]
struct Seen {
    at: Instant,
    playing: Option<Duration>,
}

/// What a supervisor knows of its Handoff's Item and Group, shared with a start that replaces
/// it.
#[derive(Debug)]
struct Known {
    /// The Item's length in seconds: as its Library Server told it at the start, else as the
    /// Group first told it, if either did.
    length: Option<f64>,
    /// What is left to do for a Handoff played to the end of its Item, if anything. Set only
    /// by the supervisor's visits, holding the Group's turn; dropped by them or by a control
    /// that leaves the Group playing ([`Supervisors::seen`]), also holding it.
    ending: Option<Ending>,
    /// What was last seen of the Group: by the start, a visit, or a control
    /// ([`Supervisors::seen`]).
    last: Seen,
    /// Last reliable old-stream position, including a paused position. Never extrapolated
    /// across a source change, whose exact time is not known.
    position: Duration,
    /// A healthy topology read showed this exact stream's Group regrouped: Takeover evidence a
    /// replacement honors even if it wins the Group's turn before the supervisor finalizes.
    regrouped: bool,
    /// The Group's members (UUIDs) a complete topology last baselined: the one the start
    /// played it by, else, after an incomplete one, the first complete read with the Group.
    /// A regroup before that read is not seen.
    members: Option<Vec<String>>,
    /// Takeover's final Progress was attempted: only removing this exact stream from the store
    /// remains, retried without reading the Group again and never written again.
    finalized: bool,
    /// A read (the supervisor's or a control's) found a foreign source, and none of this exact
    /// stream came after it: Takeover evidence kept until the exact stream is read again, and
    /// honored by a replacement as `regrouped` is.
    foreign: bool,
}

/// What a start replacing a Handoff learns from its supervisor ([`Supervisors::replaced`]).
#[derive(Debug, Default)]
pub(super) struct Replaced {
    /// The Item's length in seconds, if known.
    pub(super) length: Option<f64>,
    /// The Finished write at the end of the Item, if it is still to be made.
    pub(super) finished: Option<ProgressUpdate>,
    /// Last reliable old-stream position; none without a supervisor.
    pub(super) position: Option<Duration>,
    /// The supervisor's final Progress is settled: Finished was written, or its tries ran out
    /// (logged as lost), or Takeover's final Progress was attempted; only removing the Handoff
    /// from the store remains, so a replacement writes no Progress for it.
    pub(super) settled: bool,
    /// A healthy topology read showed the Group regrouped: Takeover, whatever the old stream
    /// does now.
    pub(super) regrouped: bool,
    /// A read found a foreign source with none of the old stream since: Takeover, unless the
    /// replacement's own read finds the old stream again.
    pub(super) foreign: bool,
    /// What the supervisor last saw of the Group; none without a supervisor.
    last: Option<Seen>,
}

impl Replaced {
    /// Progress at the end of the Item, Finished, if the Group, found stopped on the Handoff's
    /// stream at `at` on the Bridge's clock, played to the end of the Item: the pending
    /// Finished write, else one by what the supervisor last saw of it ([`played_to_end`]),
    /// judged with the Item's length as the supervisor knows it, else as the Group tells it
    /// (`told`), as a visit does.
    pub(super) fn finished_at_stop(
        &self,
        at: Instant,
        told: Option<f64>,
    ) -> Option<ProgressUpdate> {
        self.finished
            .or_else(|| played_to_end(self.last?, at, self.length.or(told)))
    }
}

/// Whether a Group `last` seen playing the Handoff's stream, and found stopped there at `at`,
/// played to the end of the Item, `length` seconds long: Progress at the end, Finished, if so.
/// It counts as played to the end when the position it was last seen playing at, moved on by
/// the time since (at most [`PLAYED_SINCE_MAX`], about how far apart two reads near the end
/// are) and by [`POSITION_GRANULARITY`], reaches the end. So a Group stopped by hand within a
/// read or two of the end may count as played to it, and one that played to its end after its
/// reads failed for longer than [`PLAYED_SINCE_MAX`] may not. The position the stopped Group
/// tells is not used: real hardware may tell 0 then.
fn played_to_end(last: Seen, at: Instant, length: Option<f64>) -> Option<ProgressUpdate> {
    let (position, length) = (last.playing?, length?);
    let played = at.saturating_duration_since(last.at).min(PLAYED_SINCE_MAX);
    let reached = (position + played + POSITION_GRANULARITY).as_secs_f64();
    ProgressUpdate::finished(length).filter(|_| reached >= length)
}

/// Takeover's final Progress for a Handoff of an Item `length` seconds long, if known: its
/// pending Finished write, unless `exact`, a read of the Handoff's exact stream, finds it played
/// again (playing or paused), as an ordinary visit drops it; else the position that read
/// reliably tells, else `cached`, the last reliable old-stream position, never Finished.
pub(super) fn takeover_progress(
    finished: Option<ProgressUpdate>,
    exact: Option<&sonos::Playback>,
    cached: Option<Duration>,
    length: Option<f64>,
) -> Option<ProgressUpdate> {
    let replayed = exact.is_some_and(played_again);
    finished.filter(|_| !replayed).or_else(|| {
        let position = exact.and_then(reliable_position).or(cached)?;
        Some(ProgressUpdate::at(position.as_secs_f64(), length).never_finished())
    })
}

/// Whether `playback`, a read of a Handoff's exact stream, finds it played again past a
/// pending end of its Item: playing or paused, as an ordinary visit takes it.
pub(super) fn played_again(playback: &sonos::Playback) -> bool {
    matches!(
        playback.state,
        sonos::TransportState::Playing | sonos::TransportState::Paused
    )
}

/// Whether `current`, a Group in a complete topology, has other members than `members`, the
/// UUIDs a Handoff's complete topology baselined.
pub(super) fn members_changed(members: &[String], current: &sonos::Group) -> bool {
    current.members.len() != members.len()
        || current
            .members
            .iter()
            .any(|member| !members.contains(&member.id))
}

/// The supervisors running, one per Group with an active Handoff, and what they act with.
pub(super) struct Supervisors<S> {
    running: Mutex<HashMap<String, Running>>,
    controls: Controls<S>,
    turns: Arc<Turns>,
    clock: Arc<dyn Clock>,
    events: watch::Receiver<u64>,
}

impl<S> std::fmt::Debug for Supervisors<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisors")
            .field("running", &self.running)
            .field("clock", &self.clock)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct Running {
    handoff: Handoff,
    stream: StreamId,
    known: Arc<Mutex<Known>>,
    /// Wakes the supervisor once a control saw the Group; dropping it stops the supervisor.
    seen: watch::Sender<()>,
    task: tokio::task::AbortHandle,
}

impl<S: Store> Supervisors<S> {
    /// None running yet; they act with `controls`, take `turns` and are timed on `clock`.
    pub(super) fn new(
        controls: Controls<S>,
        turns: Arc<Turns>,
        clock: Arc<dyn Clock>,
        events: watch::Receiver<u64>,
    ) -> Self {
        Self {
            running: Mutex::default(),
            controls,
            turns,
            clock,
            events,
        }
    }

    /// What supervisors, controls and starts act with.
    pub(super) fn controls(&self) -> &Controls<S> {
        &self.controls
    }

    /// The Bridge's clock, which supervisors are timed on.
    pub(super) fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    /// Starts supervising `handoff`, whose stream is `stream`, of an Item `length` seconds long
    /// (if known), which its Group just started playing at `position`; stops the Group's
    /// previous supervisor.
    pub(super) fn start(
        self: &Arc<Self>,
        handoff: &Handoff,
        stream: StreamId,
        length: Option<f64>,
        position: Duration,
        members: Option<Vec<String>>,
    ) {
        if length.is_none() {
            tracing::info!(
                group = handoff.group,
                library_item = handoff.library_item,
                episode = handoff.episode,
                "a Handoff's Item has no known length: it ends at the end of the Item only once \
                 its Group tells one"
            );
        }
        let seen = Seen {
            at: self.clock.now(),
            playing: Some(position),
        };
        let (sender, receiver) = watch::channel(());
        let known = Arc::new(Mutex::new(Known {
            length,
            ending: None,
            last: seen,
            position,
            regrouped: false,
            members,
            finalized: false,
            foreign: false,
        }));
        let mut events = self.events.clone();
        events.mark_unchanged();
        let supervisor = Supervisor {
            controls: self.controls.clone(),
            turns: Arc::clone(&self.turns),
            clock: Arc::clone(&self.clock),
            handoff: handoff.clone(),
            stream,
            known: Arc::clone(&known),
            events,
        };
        let forget = Forget {
            supervisors: Arc::clone(self),
            handoff: handoff.clone(),
            stream,
        };
        // Held until the entry is in, so a supervisor ending at once forgets it after.
        let mut running = self.lock();
        let task = tokio::spawn(async move {
            let _forget = forget;
            supervisor.run(receiver).await;
        });
        let started = Running {
            handoff: handoff.clone(),
            stream,
            known,
            seen: sender,
            task: task.abort_handle(),
        };
        if let Some(previous) = running.insert(handoff.group.clone(), started) {
            previous.task.abort();
        }
    }

    /// Stops the supervisor of Group `group`'s Handoff, if any.
    pub(super) fn stop(&self, group: &str) {
        let stopped = self.lock().remove(group);
        if let Some(stopped) = stopped {
            stopped.task.abort();
        }
    }

    /// What the supervisor of `stream`'s Handoff on Group `group` knows for a start replacing
    /// it, holding the Group's turn: nothing without a supervisor. What is left of the end is
    /// set and dropped only under the turn, so `finished` is a Finished write still due: the
    /// Group not seen playing on the Handoff's stream since it was found stopped at the end.
    /// What was last seen of the Group includes a control's sighting ([`Self::seen`]).
    pub(super) fn replaced(&self, group: &str, stream: &StreamId) -> Replaced {
        let running = self.lock();
        let Some(running) = running
            .get(group)
            .filter(|running| running.stream == *stream)
        else {
            return Replaced::default();
        };
        let known = lock(&running.known);
        let finished = match known.ending {
            Some(Ending::Finish { update, .. }) => Some(update),
            Some(Ending::Store) | None => None,
        };
        Replaced {
            length: known.length,
            finished,
            position: Some(known.position),
            settled: known.finalized || matches!(known.ending, Some(Ending::Store)),
            regrouped: known.regrouped,
            foreign: known.foreign,
            last: Some(known.last),
        }
    }

    /// The stream of Group `group`'s supervised Handoff and the members a complete topology
    /// baselined for it, if both are known.
    pub(super) fn baseline(&self, group: &str) -> Option<(StreamId, Vec<String>)> {
        let running = self.lock();
        let running = running.get(group)?;
        let members = lock(&running.known).members.clone()?;
        Some((running.stream, members))
    }

    /// The stream of Group `group`'s Handoff whose Takeover's final Progress was attempted,
    /// holding the Group's turn: only removing it from the store remains, so no control acts
    /// on it. A replacement stops that supervisor under the turn, so this never names another.
    pub(super) fn finalized(&self, group: &str) -> Option<StreamId> {
        let running = self.lock();
        let running = running.get(group)?;
        lock(&running.known).finalized.then_some(running.stream)
    }

    /// Tells the supervisor of Group `group`'s Handoff, if any, how a control just left the
    /// Group (`playback`), holding the Group's turn: playing on from a position, or not (also
    /// when playing without telling where). Taken under the turn, it is what was last seen of
    /// the Group from now on, until a visit reads it again; playing, it drops what was left of
    /// the end of the Item at once (logged), so neither a visit waiting for the turn nor a
    /// start replacing the Handoff acts on it. `position` is the caller's reliable old-stream
    /// position, if any; a resume from stopped must not cache the pre-resume stopped zero.
    /// Takeover evidence comes only from the control's actual reads ([`Self::sighted`]),
    /// never from this derived `playback`.
    pub(super) fn seen(&self, group: &str, playback: &Playback, position: Option<Duration>) {
        // The resulting state still schedules cadence writes after resume.
        let playing = playback
            .position
            .filter(|_| playback.state == TransportState::Playing)
            .and_then(|position| Duration::try_from_secs_f64(position).ok());
        if let Some(running) = self.lock().get(group) {
            let seen = Seen {
                at: self.clock.now(),
                playing,
            };
            let mut known = lock(&running.known);
            known.last = seen;
            if let Some(position) = position {
                known.position = position;
            }
            if playback.state == TransportState::Playing {
                drop_ending(
                    &mut known,
                    &running.handoff,
                    "a control has the Group play the Handoff",
                );
            }
            drop(known);
            running.seen.send_replace(());
        }
    }

    /// Tells the supervisor of `stream`'s Handoff on Group `group`, if that is the one
    /// running, what a control's reads last showed of that exact stream, holding the Group's
    /// turn: `foreign` sets Takeover evidence and wakes it to reconcile once it gets the turn,
    /// the exact stream clears it. `position`, the last reliable position they read on that
    /// stream, if any, is cached as one. `replayed`, any of them found that stream played
    /// again ([`played_again`]), drops what was left of the end of the Item, as a visit would.
    pub(super) fn sighted(
        &self,
        group: &str,
        stream: &StreamId,
        foreign: bool,
        replayed: bool,
        position: Option<Duration>,
    ) {
        let running = self.lock();
        let Some(running) = running
            .get(group)
            .filter(|running| running.stream == *stream)
        else {
            return;
        };
        let mut known = lock(&running.known);
        known.foreign = foreign;
        if let Some(position) = position {
            known.position = position;
        }
        if replayed {
            drop_ending(
                &mut known,
                &running.handoff,
                "a control read the Handoff played again",
            );
        }
        drop(known);
        running.seen.send_replace(());
    }

    /// Forgets the supervisor of `stream` on Group `group`, which ended by itself.
    fn ended(&self, group: &str, stream: &StreamId) {
        let mut running = self.lock();
        if running
            .get(group)
            .is_some_and(|running| running.stream == *stream)
        {
            running.remove(group);
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Running>> {
        lock(&self.running)
    }
}

/// Stopped transports may report zero on hardware (unverified). Conservatively retain the
/// earlier playing/paused observation instead.
pub(super) fn reliable_position(playback: &sonos::Playback) -> Option<Duration> {
    playback.position.filter(|_| {
        matches!(
            playback.state,
            sonos::TransportState::Playing | sonos::TransportState::Paused
        )
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forgets a supervisor once its task is done, however: returned, aborted or panicked (which
/// it logs).
struct Forget<S: Store> {
    supervisors: Arc<Supervisors<S>>,
    handoff: Handoff,
    stream: StreamId,
}

impl<S: Store> Drop for Forget<S> {
    fn drop(&mut self) {
        let handoff = &self.handoff;
        if std::thread::panicking() {
            tracing::error!(
                group = handoff.group,
                user_id = handoff.started_by.user_id,
                library_item = handoff.library_item,
                episode = handoff.episode,
                "a Handoff's supervisor panicked: the Handoff stays, unsupervised"
            );
        }
        self.supervisors.ended(&handoff.group, &self.stream);
    }
}

/// What one Handoff's supervisor acts with.
struct Supervisor<S> {
    controls: Controls<S>,
    turns: Arc<Turns>,
    clock: Arc<dyn Clock>,
    /// The supervised Handoff, as it started.
    handoff: Handoff,
    stream: StreamId,
    known: Arc<Mutex<Known>>,
    events: watch::Receiver<u64>,
}

/// What is left to do for a Handoff played to the end of its Item.
#[derive(Debug, Clone, Copy)]
enum Ending {
    /// Writing `update`, Progress at the end, Finished, for the `attempt`th time.
    Finish { update: ProgressUpdate, attempt: u8 },
    /// Ending the Handoff in the store, after a storage failure.
    Store,
}

/// What a visit leaves for the next one, which then comes at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Then {
    /// Nothing: the next visit comes at its time.
    Wait,
    /// The Finished write it found due without asking whom the key acts for first: the next
    /// visit asks, then writes it, the Group still found stopped there.
    Finish,
    /// The cadence write it found due without asking whom the key acts for first (the Group
    /// not seen playing before it): the next visit asks, then writes it as the cadence's, if
    /// it still finds the Group playing there. Not once the reads near the end of the Item
    /// have begun for the Group as last seen: the next visit is one of them then, neither
    /// asking nor writing. Nor if a control paused the Group in between: that visit, not
    /// seeing it playing when it began, neither asks nor writes.
    Write,
}

/// A near-end visit either leaves work or requests full current-state reconciliation.
enum Visit {
    Next(Then),
    Reconcile,
}

/// Forgets what was left of the end of `handoff`'s Item in `known`, if anything, as `why`
/// says it no longer is (logged).
fn drop_ending(known: &mut Known, handoff: &Handoff, why: &'static str) {
    let Some(ending) = known.ending.take() else {
        return;
    };
    let pending = match ending {
        Ending::Finish { .. } => "the Finished write, not made",
        Ending::Store => "ending the Handoff, after Finished was written or its tries ran out",
    };
    tracing::info!(
        group = handoff.group,
        user_id = handoff.started_by.user_id,
        library_item = handoff.library_item,
        episode = handoff.episode,
        why,
        pending,
        "a Handoff played to the end of its Item goes on"
    );
}

impl<S: Store> Supervisor<S> {
    /// Supervises until the Handoff ends, or `seen` is dropped.
    async fn run(&self, mut seen: watch::Receiver<()>) {
        let mut events = self.events.clone();
        let started = self.known().last.at;
        let mut tick = started + CADENCE;
        let mut not_before = started;
        let mut then = Then::Wait;
        // Reconcile once after start: hints may have arrived since membership was captured.
        let mut event_due: Option<Instant> = Some(started);
        let mut reconcile = true;
        loop {
            let Known { ending, last, .. } = *self.known();
            // The next read for the end of the Item, when that is all there is to do: also for
            // a visit left to make a Finished write that a control dropped, the Group playing.
            let end = match (then, ending) {
                (Then::Wait | Then::Finish, None) => self.end_due(&last, not_before),
                _ => None,
            };
            let wake = match (then, ending) {
                (Then::Finish | Then::Write, _) => not_before,
                (Then::Wait, Some(_)) => tick,
                (Then::Wait, None) => end.map_or(tick, |end| end.min(tick)),
            };
            let scheduled = wake.max(not_before);
            let wake = event_due.map_or(wake.max(not_before), |due| due.min(wake.max(not_before)));
            tokio::select! {
                // A control's sighting first, so a visit on a passed wake acts on it.
                biased;
                changed = seen.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    // What a control saw is already what was last seen ([`Supervisors::seen`]).
                    seen.mark_unchanged();
                    // A foreign source it read is reconciled at once ([`Supervisors::sighted`]).
                    if self.known().foreign {
                        event_due = Some(self.clock.now());
                        reconcile = true;
                    }
                    continue;
                }
                changed = events.changed() => {
                    if changed.is_err() { return; }
                    event_due = Some(self.clock.now());
                    reconcile = true;
                    continue;
                }
                () = self.clock.sleep_until(wake) => {}
            }
            let now = self.clock.now();
            let reading_end_by = |at: Instant| self.end_due(&last, at) == Some(at);
            if reconcile || now >= tick {
                // Failed hints retry on the existing schedule. Near-end cadence eligibility
                // is judged at the tick or a later sighting, not this potentially late wake:
                // a pre-end tick must still write even if its visit runs into the end reads.
                let cadence = if then == Then::Write {
                    !reading_end_by(now)
                } else {
                    now >= tick && !end.is_some_and(|_| reading_end_by(tick.max(last.at)))
                };
                if cadence || event_due.is_none() || scheduled <= now {
                    while tick <= now {
                        tick += CADENCE;
                    }
                }
                if event_due.is_none() || scheduled <= now {
                    not_before = now + END_RECHECK;
                }
                event_due = None;
                match self.event(cadence, then == Then::Finish).await {
                    Break(()) => return,
                    Continue((retry, next)) => {
                        reconcile = retry;
                        if next != Then::Wait {
                            not_before = now;
                        }
                        // An event that couldn't make the first Finished attempt (busy,
                        // unreadable) leaves it to the cadence, never to a retry every second.
                        then = next;
                    }
                }
                continue;
            }
            // Only pending cadence work can write between ticks; other visits read the end.
            let wanted = then == Then::Write;
            let cadence = wanted && !reading_end_by(now);
            if wanted && !cadence {
                tracing::debug!(
                    group = self.handoff.group,
                    user_id = self.handoff.started_by.user_id,
                    library_item = self.handoff.library_item,
                    episode = self.handoff.episode,
                    "a cadence Progress write not made: among the reads near the end of the Item"
                );
            }
            // Spaced from when this visit began, so a visit that learns nothing never spins.
            not_before = now + END_RECHECK;
            let Continue(next) = self.visit(cadence, then == Then::Finish).await else {
                return;
            };
            // Only after a visit that found a write due without asking first, never after one
            // that asked: no visit that learns nothing comes at once.
            then = match next {
                Visit::Next(next) => next,
                Visit::Reconcile => {
                    reconcile = true;
                    event_due = Some(self.clock.now());
                    Then::Wait
                }
            };
            if then != Then::Wait {
                not_before = now;
            }
        }
    }

    /// Revalidate the exact stream and read playback after every turn acquisition, including
    /// after an out-of-turn identity check. A replacement stops this supervisor in active().
    async fn takeover_read(
        &self,
        due: bool,
    ) -> ControlFlow<(), Option<(super::Turn, GroupHandoff, Instant, Option<sonos::Playback>)>>
    {
        let group = &self.handoff.group;
        let turn = self.turns.of(group);
        let Ok(held) = turn
            .take(group, CONTROL_TURN_TIME, "a Takeover check not made")
            .await
        else {
            self.skipped(due, "the Group was busy");
            return Continue(None);
        };
        let Some(found) = self.active().await? else {
            self.skipped(due, "storage failed");
            return Continue(None);
        };
        let at = self.clock.now();
        let playback = self
            .controls
            .playback(group, &mut Budget(GROUP_TIME))
            .await
            .ok();
        Continue(Some((held, found, at, playback)))
    }

    /// Reads topology before the turn, then reconciles current playback under the turn.
    /// Notification payloads never identify which Handoff ends; stale snapshots are harmless.
    /// `first_finish`: the first Finished write, found due without asking first, is made now
    /// if the Group is still found stopped there; other pending Finished retries wait for a
    /// `cadence` tick.
    async fn event(&self, cadence: bool, first_finish: bool) -> ControlFlow<(), (bool, Then)> {
        if self.known().finalized {
            return self.end_takeover().await;
        }
        let group = &self.handoff.group;
        let due = cadence && self.known().last.playing.is_some();
        let finishing = cadence || first_finish;
        // Topology and identity checks do not hold the Group's turn. A failed or incomplete
        // read is no verdict: playback is still reconciled, and the hint is retried.
        let (retry, groups) =
            match tokio::time::timeout(GROUP_TIME, self.controls.sonos.topology()).await {
                Ok(Ok((groups, true))) => (false, groups),
                Ok(Ok((_, false))) => {
                    tracing::warn!(group, "an incomplete Sonos event topology is no verdict");
                    (true, Vec::new())
                }
                Ok(Err(error)) => {
                    tracing::warn!(group, %error, "cannot reconcile Sonos event topology");
                    (true, Vec::new())
                }
                Err(_) => {
                    tracing::warn!(group, "Sonos event topology timed out");
                    (true, Vec::new())
                }
            };
        let current = groups.iter().find(|current| current.id == *group);
        // Confirmed before any await, so a replacement winning the turn honors it.
        let regrouped = {
            let mut known = self.known();
            if known.members.is_none()
                && let Some(current) = current
            {
                let members = current.members.iter().map(|member| member.id.clone());
                known.members = Some(members.collect());
            }
            let regrouped = !groups.is_empty()
                && current.is_none_or(|current| {
                    known
                        .members
                        .as_ref()
                        .is_some_and(|members| members_changed(members, current))
                });
            known.regrouped |= regrouped;
            known.regrouped
        };
        let Some(before) = self.active().await? else {
            self.skipped(due, "storage failed");
            return Continue((true, Then::Wait));
        };
        // A pending Finished is retried at cadence ticks only, never on unrelated hints (its
        // first attempt is made at once); confirmed Takeover still makes its final attempt.
        let needs_check = regrouped || {
            let known = self.known();
            cadence && known.last.playing.is_some()
                || finishing && matches!(known.ending, Some(Ending::Finish { .. }))
        };
        let mut checked = if needs_check {
            Some(
                self.controls
                    .check(&before.active, Wanted::No, &mut Budget(CHECK_TIME))
                    .await
                    .acting,
            )
        } else {
            None
        };
        if matches!(checked, Some(Acting::Revoked)) {
            return Break(());
        }
        let Some((turn, mut found, mut at, mut playback)) = self.takeover_read(due).await? else {
            return Continue((true, Then::Wait));
        };
        let mut held = Some(turn);
        let mut changed_source = self.foreign(playback.as_ref());
        if changed_source && checked.is_none() {
            // A source hint that really changed needs a key check, but never while holding
            // the turn. Re-read playback after reacquiring it: a control may have restored it.
            drop(held.take());
            checked = Some(
                self.controls
                    .check(&before.active, Wanted::No, &mut Budget(CHECK_TIME))
                    .await
                    .acting,
            );
            if matches!(checked, Some(Acting::Revoked)) {
                return Break(());
            }
            let Some((turn, current, current_at, current_playback)) =
                self.takeover_read(due).await?
            else {
                return Continue((true, Then::Wait));
            };
            held = Some(turn);
            found = current;
            at = current_at;
            playback = current_playback;
            // The foreign source read is evidence until this exact stream is seen again (here
            // or by a control meanwhile): an empty or failed re-read is no restoration.
            // `found` revalidated the Handoff.
            changed_source = self.foreign(playback.as_ref());
        }
        if !regrouped && !changed_source {
            let Some(playback) = playback else {
                self.skipped(due, "the Group did not tell what it plays");
                return Continue((true, Then::Wait));
            };
            if !plays_stream(&playback, &self.stream) {
                self.empty_source(at, cadence);
                return Continue((retry, Then::Wait));
            }
            return self
                .observed(&found, &playback, at, cadence, checked, finishing)
                .await
                .map_continue(|next| (retry, next));
        }
        let (position, length, ending) = {
            let known = self.known();
            (known.position, known.length, known.ending)
        };
        if !matches!(ending, Some(Ending::Store)) {
            let finished = match ending {
                Some(Ending::Finish { update, .. }) => Some(update),
                None | Some(Ending::Store) => None,
            };
            // Regrouping can leave the old coordinator reading the old stream reliably.
            let exact = playback
                .as_ref()
                .filter(|playback| plays_stream(playback, &self.stream));
            if let Some(update) = takeover_progress(finished, exact, Some(position), length)
                && let Some(acting) = checked
            {
                match self.write(&found, acting, update, "Takeover").await {
                    Wrote::Revoked => return Break(()),
                    Wrote::Not if update.is_finished() => {
                        tracing::error!(
                            group,
                            user_id = found.active.handoff.started_by.user_id,
                            library_item = found.active.handoff.library_item,
                            episode = found.active.handoff.episode,
                            position = update.current_time(),
                            finished = update.is_finished(),
                            "Finished at the end of a Handoff's Item was never written: lost on Takeover"
                        );
                    }
                    Wrote::Written | Wrote::Not => {}
                }
            }
        }
        self.known().finalized = true;
        let _held = held;
        self.end_takeover().await
    }

    /// Removes this exact stream's Handoff once Takeover's final Progress was attempted; a
    /// storage failure is retried by the next reconciliation, without reading or writing again.
    async fn end_takeover(&self) -> ControlFlow<(), (bool, Then)> {
        match self.controls.store.end_handoff(&self.stream).await {
            Ok(_) => {
                tracing::info!(group = self.handoff.group, "Handoff ended by Takeover");
                Break(())
            }
            Err(error) => {
                self.storage_failed("end a Handoff on Takeover", &error);
                Continue((true, Then::Wait))
            }
        }
    }

    /// When the Group, `last` seen as given, is next read for the end of the Item, not before
    /// `after`: from [`END_SLACK`] before it is expected there. None unless it was seen playing
    /// and the length is known; nor once it is seen past the end by more than [`END_SLACK`]
    /// (the length was wrong), or a read would come more than a [`CADENCE`] after the expected
    /// end (the Group can't be read): the cadence's visits go on then.
    fn end_due(&self, last: &Seen, after: Instant) -> Option<Instant> {
        let position = last.playing?;
        let length = Duration::try_from_secs_f64(self.known().length?).ok()?;
        if position > length + END_SLACK {
            return None;
        }
        let end = last.at.checked_add(length.saturating_sub(position))?;
        let from = end.checked_sub(END_SLACK).unwrap_or(last.at).max(last.at);
        let due = from.max(after);
        (due <= end.checked_add(CADENCE)?).then_some(due)
    }

    /// Reads what the Group plays, holding its turn, and acts on it. On a `cadence` visit, a
    /// Group playing the Handoff's stream gets its position written as Progress; one not seen
    /// playing when the visit began, so the key not asked about first, gets it written by the
    /// next visit, at once ([`Then::Write`]), unless the reads near the end of the Item have
    /// begun for it by then or a control paused it in between. A Group that stopped there,
    /// having played to the end of the Item ([`played_to_end`]), gets Progress at the end
    /// written Finished, and the Handoff ends; on a visit that didn't check the key first,
    /// that write is left pending for the next visit, which comes at once ([`Then::Finish`]).
    /// One still stopped there, not seen playing since, gets what is left of that done.
    /// A foreign URI requests reconciliation. An empty URI clears the sighting but preserves
    /// a known Finished for a later Takeover or return to the old stream; neither missing
    /// URI nor discovery alone proves Takeover. Updates sightings only for old-stream reads
    /// in a known playing/paused/stopped state; breaks once the Handoff ended. `first_finish`
    /// as for [`Self::event`].
    async fn visit(&self, cadence: bool, first_finish: bool) -> ControlFlow<(), Visit> {
        let group = self.handoff.group.as_str();
        let Known { ending, last, .. } = *self.known();
        // A cadence write is due: logged when it is skipped.
        let due = cadence && last.playing.is_some();
        // Checked before taking the turn, as the Library Server may be slow; only when a write
        // is due: a cadence write, or a Finished write pending. Other visits, every second
        // near the end, read the Group without, so their reads stay about a second apart
        // ([`PLAYED_SINCE_MAX`]).
        let checked = if due || matches!(ending, Some(Ending::Finish { .. })) {
            let Some(found) = self.active().await? else {
                self.skipped(due, "storage failed");
                return Continue(Visit::Next(Then::Wait));
            };
            let mut time = Budget(CHECK_TIME);
            let checked = self
                .controls
                .check(&found.active, Wanted::No, &mut time)
                .await;
            if let Acting::Revoked = checked.acting {
                return Break(());
            }
            Some(checked.acting)
        } else {
            None
        };
        let turn = self.turns.of(group);
        let not_done = "a supervision visit not made";
        let Ok(_turn) = turn.take(group, CONTROL_TURN_TIME, not_done).await else {
            self.skipped(due, "the Group was busy");
            return Continue(Visit::Next(Then::Wait));
        };
        // A start or control may have come first.
        let Some(found) = self.active().await? else {
            self.skipped(due, "storage failed");
            return Continue(Visit::Next(Then::Wait));
        };
        // Where the Group is when asked.
        let at = self.clock.now();
        let Ok(playback) = self.controls.playback(group, &mut Budget(GROUP_TIME)).await else {
            self.skipped(due, "the Group did not tell what it plays");
            return Continue(Visit::Next(Then::Wait));
        };
        // Kept for the reconciliation, which may read the Group empty by then.
        if self.foreign(Some(&playback)) {
            tracing::warn!(
                group,
                "a supervision read found a foreign source; reconciling Takeover"
            );
            return Continue(Visit::Reconcile);
        }
        if !plays_stream(&playback, &self.stream) {
            self.empty_source(at, cadence);
            return Continue(Visit::Next(Then::Wait));
        }
        self.observed(
            &found,
            &playback,
            at,
            cadence,
            checked,
            cadence || first_finish,
        )
        .await
        .map_continue(Visit::Next)
    }

    /// No source is positive evidence of neither playback nor Takeover. Preserve an already
    /// known Finished, but stop scheduling writes from an obsolete playing sighting.
    fn empty_source(&self, at: Instant, cadence: bool) {
        let due = cadence && self.known().last.playing.is_some();
        self.saw(at, None);
        self.skipped(due, "the Group tells no source");
    }

    /// Applies a successful old-stream read while the caller still holds the Group's turn.
    /// A pending Finished write is made only when `finishing`: at a cadence tick, or as its
    /// first attempt; a key check made for anything else never spends a retry.
    async fn observed(
        &self,
        found: &GroupHandoff,
        playback: &sonos::Playback,
        at: Instant,
        cadence: bool,
        checked: Option<Acting<'_>>,
        finishing: bool,
    ) -> ControlFlow<(), Then> {
        let group = self.handoff.group.as_str();
        let due = cadence && self.known().last.playing.is_some();
        let length = {
            let mut known = self.known();
            known.length = known.length.or_else(|| told_length(playback));
            known.length
        };
        if let Some(position) = reliable_position(playback) {
            self.known().position = position;
        }
        match playback.state {
            sonos::TransportState::Playing => {
                self.drop_ending("the Group plays the Handoff again");
                let Some(position) = playback.position else {
                    self.skipped(due, "the Group plays without telling where");
                    return Continue(Then::Wait);
                };
                self.saw(at, Some(position));
                match (cadence, checked) {
                    (true, Some(acting)) => {
                        let update = ProgressUpdate::at(position.as_secs_f64(), length);
                        if let Wrote::Revoked = self.write(found, acting, update, "cadence").await {
                            return Break(());
                        }
                    }
                    // Not seen playing when the visit began (resumed outside the App, say, or
                    // by a control while it waited for the turn), so not checked.
                    (true, None) => return Continue(Then::Write),
                    (false, _) => {}
                }
            }
            sonos::TransportState::Paused => {
                self.drop_ending("the Group is paused on the Handoff");
                self.saw(at, None);
            }
            sonos::TransportState::Stopped => {
                let previous = self.saw(at, None);
                let Some(position) = previous.playing else {
                    // What is left of the end now, holding the turn: a control that left the
                    // Group playing while the visit waited dropped it.
                    let ending = self.known().ending;
                    match (ending, checked) {
                        (Some(Ending::Store), _) => self.end(found).await?,
                        (Some(Ending::Finish { update, attempt }), Some(acting)) if finishing => {
                            self.finish(found, acting, update, attempt).await?;
                        }
                        _ => {}
                    }
                    return Continue(Then::Wait);
                };
                // Nothing is left of the end here: seen playing since it was found, by a visit
                // or a control, either dropped it.
                match (played_to_end(previous, at, length), checked) {
                    (Some(update), Some(acting)) => {
                        self.finish(found, acting, update, 1).await?;
                    }
                    (Some(update), None) => {
                        self.known().ending = Some(Ending::Finish { update, attempt: 1 });
                        return Continue(Then::Finish);
                    }
                    (None, _) => {
                        let gap = at.saturating_duration_since(previous.at);
                        self.stopped_short(position, gap, length);
                    }
                }
            }
            sonos::TransportState::Transitioning | sonos::TransportState::Unknown => {
                if due {
                    tracing::info!(
                        group,
                        user_id = self.handoff.started_by.user_id,
                        library_item = self.handoff.library_item,
                        episode = self.handoff.episode,
                        state = ?playback.state,
                        "a cadence Progress write skipped: the Group is between states"
                    );
                }
            }
        }
        Continue(Then::Wait)
    }

    /// Records what a visit saw of the Group at `at`: playing on from `playing`, or not.
    /// Returns what was seen of it before.
    fn saw(&self, at: Instant, playing: Option<Duration>) -> Seen {
        std::mem::replace(&mut self.known().last, Seen { at, playing })
    }

    /// Logs that the Group, last seen playing at `position` `gap` before it was found stopped
    /// on the Handoff's stream, did so without having played to the end of the Item, `length`
    /// seconds long if known.
    fn stopped_short(&self, position: Duration, gap: Duration, length: Option<f64>) {
        let handoff = &self.handoff;
        let (position, gap) = (position.as_secs(), gap.as_secs_f64());
        match length {
            Some(length) => tracing::info!(
                group = handoff.group,
                library_item = handoff.library_item,
                episode = handoff.episode,
                position,
                gap,
                length,
                "a Group stopped short of the end of its Handoff's Item, or was not read often \
                 enough near it to tell: nothing written, the Handoff stays"
            ),
            None => tracing::info!(
                group = handoff.group,
                library_item = handoff.library_item,
                episode = handoff.episode,
                position,
                gap,
                "a Group stopped before the end of its Handoff's Item was known to be reached: \
                 nothing written, the Handoff stays"
            ),
        }
    }

    /// Writes `update`, Progress at the end of the Item, Finished, for the `attempt`th time,
    /// holding the Group's turn, and ends the Handoff once written; tried again at the next
    /// cadence tick when not, up to [`FINISH_TRIES`] attempts, after which the Handoff ends
    /// without it. A revoked key ends it at once.
    async fn finish(
        &self,
        found: &GroupHandoff,
        acting: Acting<'_>,
        update: ProgressUpdate,
        attempt: u8,
    ) -> ControlFlow<()> {
        match self.write(found, acting, update, "end of Item").await {
            Wrote::Written => self.end(found).await,
            Wrote::Revoked => Break(()),
            Wrote::Not if attempt < FINISH_TRIES => {
                self.known().ending = Some(Ending::Finish {
                    update,
                    attempt: attempt + 1,
                });
                Continue(())
            }
            Wrote::Not => {
                let handoff = &found.active.handoff;
                tracing::error!(
                    group = handoff.group,
                    user_id = handoff.started_by.user_id,
                    library_item = handoff.library_item,
                    episode = handoff.episode,
                    position = update.current_time(),
                    finished = update.is_finished(),
                    attempts = attempt,
                    "Finished at the end of a Handoff's Item was never written: lost; the Handoff ends without it"
                );
                self.end(found).await
            }
        }
    }

    /// Ends `found`, played to its end, holding the Group's turn; tried again later if storage
    /// fails.
    async fn end(&self, found: &GroupHandoff) -> ControlFlow<()> {
        let handoff = &found.active.handoff;
        match self.controls.store.end_handoff(&found.stream).await {
            Ok(_) => {
                tracing::info!(
                    group = handoff.group,
                    library_item = handoff.library_item,
                    episode = handoff.episode,
                    "Handoff played to the end of its Item, ended"
                );
                Break(())
            }
            Err(error) => {
                self.storage_failed("end a Handoff played to its end", &error);
                self.known().ending = Some(Ending::Store);
                Continue(())
            }
        }
    }

    /// Forgets what was left of the end of the Item, if anything, as `why` says it no longer
    /// is (logged).
    fn drop_ending(&self, why: &'static str) {
        drop_ending(&mut self.known(), &self.handoff, why);
    }

    /// Logs a cadence write skipped for `reason`, if one was `due`.
    fn skipped(&self, due: bool, reason: &'static str) {
        if due {
            let handoff = &self.handoff;
            tracing::warn!(
                group = handoff.group,
                user_id = handoff.started_by.user_id,
                library_item = handoff.library_item,
                episode = handoff.episode,
                reason,
                "a cadence Progress write skipped"
            );
        }
    }

    /// Logs a storage failure during `operation`.
    fn storage_failed(&self, operation: &'static str, error: &store::Error) {
        let handoff = &self.handoff;
        tracing::error!(
            operation,
            group = handoff.group,
            library_item = handoff.library_item,
            episode = handoff.episode,
            error = crate::error_chain(error),
            "storage failed"
        );
    }

    /// The Group's active Handoff, if it is still the supervised one; none when storage
    /// failed (logged). Breaks once the Handoff is gone: ended, or another on the Group.
    async fn active(&self) -> ControlFlow<(), Option<GroupHandoff>> {
        match self.controls.store.group_handoff(&self.handoff.group).await {
            Ok(Some(found)) if found.stream == self.stream => Continue(Some(found)),
            Ok(_) => Break(()),
            Err(error) => {
                self.storage_failed("look up a supervised Group's Handoff", &error);
                Continue(None)
            }
        }
    }

    async fn write(
        &self,
        found: &GroupHandoff,
        acting: Acting<'_>,
        update: ProgressUpdate,
        cause: &'static str,
    ) -> Wrote {
        let mut time = Budget(WRITE_TIME);
        self.controls
            .write_progress(&found.active, acting, update, cause, &mut time)
            .await
    }

    /// Applies a read of what the Group plays to the Takeover evidence and returns it: a
    /// foreign source sets it, this exact stream clears it, an empty or failed read keeps it.
    fn foreign(&self, playback: Option<&sonos::Playback>) -> bool {
        let mut known = self.known();
        if let Some(foreign) = playback.and_then(|playback| sighting(playback, &self.stream)) {
            known.foreign = foreign;
        }
        known.foreign
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        lock(&self.known)
    }
}

//! Local playback: playing an Item on the phone from the Bridge's stream, through a
//! [`LocalPlayer`], and reporting where it is so the Bridge writes Progress (PRD "Progress
//! cadence"): every [`REPORT_EVERY`] while playing, and at once on pause, skip and stop; at the
//! end of the Item, or when the player fails, the Local session ends with its last position.
//!
//! [`LocalPlayback`] runs all of it on one task, one step at a time: the App's buttons, the
//! player's events (lock screen and Control Center, interruptions, the end of the Item), the
//! timer and the Bridge's answers go through the same steps. Each step acts on the player at
//! once; what it tells the Bridge goes to a second task, which sends one call at a time, so a
//! slow Bridge never holds back the player. A report still waiting to be sent gives way to a
//! newer one, or to the end. Every call names the Local session by its stream's path, so one
//! that arrives late can't touch a Local session started since.
//!
//! App logic depends only on the [`LocalPlayer`] trait: the iOS App plugs in AVPlayer
//! (`crate::ios`), tests a fake. Where no player is plugged in (any App built for something
//! other than iOS), Local playback is not offered.
//!
//! A report that fails doesn't stop playback; the Now playing screen says why. One that couldn't
//! reach the Bridge (`bridge_unreachable`, a call timing out included) while paused, and that
//! no newer report followed, is sent again every [`REPORT_EVERY`] until it reaches the Bridge
//! or anything newer is reported; while playing, the timer's next report stands in for it.
//! The position waiting is kept in memory only, for the Local playback it was taken in: Stop,
//! the end, another start or the App going away forget it. One that tells the Local session
//! is gone on the Bridge (`api_key_rejected`, `session_invalid`, `no_local_session`) stops
//! playback here too; so does a player that can't play the stream. Why it stopped is kept
//! ([`LocalPlayback::take_halted`]) for the App to tell the person.
//!
//! The end (Stop, the end of the Item, a player failure) stops the player at once. If it
//! couldn't reach the Bridge, it is kept, in memory only, and sent again every
//! [`REPORT_EVERY`], before the next start ([`LocalPlayback::stop`]), and before the App marks
//! its Item or plays it on a Group ([`LocalPlayback::land_end`]), until the Bridge
//! answers it: it wins over every report before it, whichever way the position moved. One end
//! at most waits, that of the Local session started last; another start, leaving the session
//! ([`LocalPlayback::forget`], which also waits until any end already handed to the sender
//! is answered) or the App going away drop it. A retry finding its Local
//! session already ended (`no_local_session`: the end before it landed, only its answer was
//! lost) counts as done. Any answer other than `bridge_unreachable` settles it.
//!
//! Calls go out with the process-wide Bridge address and session token. The App leaves a
//! session only after [`LocalPlayback::stop`] and [`LocalPlayback::forget`], so nothing of its
//! Local playback goes out as the next one; while it ends a replaced session with that one's
//! token, it holds calls back ([`LocalPlayback::hold_calls`]).

use std::collections::VecDeque;
use std::fmt::{self, Debug};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use api::{ApiError, ItemId};
use clock::Clock;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, mpsc, oneshot};

/// How often the App reports its position while playing.
pub const REPORT_EVERY: Duration = Duration::from_secs(30);

/// The two time skips available on the phone, without Sonos chapter controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalSkip {
    Back15,
    Forward30,
}

impl LocalSkip {
    pub(crate) fn seconds(self) -> i32 {
        match self {
            Self::Back15 => -15,
            Self::Forward30 => 30,
        }
    }
}

/// A Playback speed Local playback offers. Every time Local playback tells, it tells in media
/// seconds (seconds into the Item), whatever the speed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Speed {
    #[default]
    #[serde(rename = "1.0")]
    Normal,
    #[serde(rename = "1.25")]
    X1_25,
    #[serde(rename = "1.5")]
    X1_5,
    #[serde(rename = "1.75")]
    X1_75,
    #[serde(rename = "2.0")]
    X2,
}

impl Speed {
    /// Every speed, slowest first.
    pub const ALL: [Speed; 5] = [
        Speed::Normal,
        Speed::X1_25,
        Speed::X1_5,
        Speed::X1_75,
        Speed::X2,
    ];

    /// Media seconds played per second.
    pub fn rate(self) -> f32 {
        match self {
            Self::Normal => 1.0,
            Self::X1_25 => 1.25,
            Self::X1_5 => 1.5,
            Self::X1_75 => 1.75,
            Self::X2 => 2.0,
        }
    }
}

/// What a [`LocalPlayer`] loads: an Item's stream with what the lock screen shows of it.
/// Times are seconds. Its `Debug` output leaves out the URLs, which let anyone holding them
/// fetch the Item while its Local session lasts.
#[derive(Clone, PartialEq)]
pub struct Media {
    /// The stream's full URL on the Bridge.
    pub url: String,
    /// Where to start playing.
    pub start_at: f64,
    pub title: String,
    /// An audiobook's author, or an episode's podcast.
    pub artist: Option<String>,
    /// The cover's full URL on the Bridge, if the Item has one.
    pub artwork_url: Option<String>,
    pub duration: Option<f64>,
    /// The speed it plays at.
    pub speed: Speed,
}

impl Debug for Media {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Media")
            .field("url", &"REDACTED")
            .field("start_at", &self.start_at)
            .field("title", &self.title)
            .field("artist", &self.artist)
            .field(
                "artwork_url",
                &self.artwork_url.as_ref().map(|_| "REDACTED"),
            )
            .field("duration", &self.duration)
            .field("speed", &self.speed)
            .finish()
    }
}

/// What happened to a [`LocalPlayer`] outside the App's own calls, for App logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayerEvent {
    /// Play from the lock screen, Control Center or headphones.
    Play,
    /// Pause from there.
    Pause,
    /// Play/pause toggle from there.
    Toggle,
    /// 15 s back or 30 s forward from there.
    Skip(LocalSkip),
    /// iOS interrupted playback (a phone call, say); the player stopped playing.
    InterruptionBegan,
    /// The interruption ended; `resume` if iOS says playback should go on.
    InterruptionEnded { resume: bool },
    /// The Item played to its end.
    Ended,
    /// The player can't play the stream.
    Failed,
}

/// Where [`LocalPlayer`] events go.
pub type PlayerEvents = mpsc::UnboundedSender<PlayerEvent>;

/// Plays a stream on the phone, and sends what happens to it otherwise as [`PlayerEvent`]s.
/// Only [`LocalPlayer::pause`] waits for the main thread, and only the Local playback task
/// calls it, never the main thread; [`LocalPlayer::position`] is a cached read, also made while
/// screens render.
pub trait LocalPlayer: Debug + Send + Sync + 'static {
    /// Loads `media`, replacing whatever was loaded, and plays it from `media.start_at`.
    fn load(&self, media: &Media);
    fn play(&self);
    /// Pauses, and answers where it paused, in seconds: exactly, as the next play goes on
    /// from there.
    fn pause(&self) -> f64;
    /// Moves to `position` seconds in, playing or paused as it was.
    fn seek(&self, position: f64);
    /// Plays at `speed` from now on, whenever it plays; neither plays on nor moves.
    fn set_speed(&self, speed: Speed);
    /// Stops and forgets what was loaded; the lock screen shows nothing of it any more.
    fn unload(&self);
    /// Seconds into what is loaded, as of the last second or so; 0 without anything.
    fn position(&self) -> f64;
}

/// Local playback as the screens show it. Times are seconds. Its `Debug` output leaves out the
/// cover's URL, as [`Media`]'s does.
#[derive(Clone, PartialEq)]
pub struct LocalStatus {
    pub item: ItemId,
    pub title: String,
    /// An audiobook's author, or an episode's podcast.
    pub artist: Option<String>,
    /// The cover's full URL, if the Item has one.
    pub artwork_url: Option<String>,
    pub duration: Option<f64>,
    pub position: f64,
    pub playing: bool,
    pub speed: Speed,
    /// Why the last report failed, until one succeeds.
    pub report_failed: Option<ApiError>,
}

impl Debug for LocalStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalStatus")
            .field("item", &self.item)
            .field("title", &self.title)
            .field("artist", &self.artist)
            .field(
                "artwork_url",
                &self.artwork_url.as_ref().map(|_| "REDACTED"),
            )
            .field("duration", &self.duration)
            .field("position", &self.position)
            .field("playing", &self.playing)
            .field("speed", &self.speed)
            .field("report_failed", &self.report_failed)
            .finish()
    }
}

/// Why Local playback stopped on its own, rather than by [`LocalPlayback::stop`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Halted {
    /// The Bridge answered this to a report: the Local session, or the session, is gone. Or,
    /// at the end of the Item or after the player failed, the last report failed with it.
    Api(ApiError),
    /// The player couldn't play the stream.
    PlayerFailed,
}

impl Halted {
    /// Whether it ends the session, which then matters more than anything else.
    fn ends_session(&self) -> bool {
        matches!(
            self,
            Self::Api(ApiError::ApiKeyRejected | ApiError::SessionInvalid)
        )
    }
}

/// Local playback: a handle on the task that runs it. Clones share it; the task ends once
/// every clone is gone.
#[derive(Debug, Clone)]
pub struct LocalPlayback {
    commands: mpsc::UnboundedSender<Command>,
    shared: Arc<Shared>,
    /// Held by the sender task for each call, and by [`LocalPlayback::hold_calls`].
    calls: Arc<AsyncMutex<()>>,
}

#[derive(Debug)]
struct Shared {
    player: Arc<dyn LocalPlayer>,
    /// What plays, if anything.
    now: Mutex<Option<Now>>,
    /// Why Local playback last stopped on its own, until the App takes it.
    halted: Mutex<Option<Halted>>,
}

/// What plays, apart from the player's position.
struct Now {
    item: ItemId,
    /// The path of its Local session's stream, which names it to the Bridge.
    stream: String,
    media: Media,
    playing: bool,
    /// Paused by an interruption while playing: it resumes if iOS says so.
    interrupted: bool,
    report_failed: Option<ApiError>,
}

impl Debug for Now {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Now")
            .field("item", &self.item)
            .field("media", &self.media)
            .field("playing", &self.playing)
            .field("interrupted", &self.interrupted)
            .field("report_failed", &self.report_failed)
            .finish_non_exhaustive()
    }
}

/// A step asked of the task, with where it says it's done: once it acted on the player, not
/// once the Bridge answered; a stop once the Bridge answered its end, or, with nothing
/// playing, every call still on its way; a forget once every call before it is answered.
#[derive(Debug)]
enum Command {
    Start(Box<Now>, oneshot::Sender<()>),
    Toggle(oneshot::Sender<()>),
    Skip(LocalSkip, oneshot::Sender<()>),
    /// Answers whether something was loaded to take it.
    Speed(Speed, oneshot::Sender<bool>),
    Stop(oneshot::Sender<Result<(), ApiError>>),
    /// As [`Command::Stop`] with nothing playing, for the end of this Item only.
    Land(ItemId, oneshot::Sender<Result<(), ApiError>>),
    Forget(oneshot::Sender<()>),
}

/// A position to tell the Bridge, in the Local session whose stream's path is `stream`.
#[derive(Clone)]
struct Report {
    stream: String,
    position: f64,
    duration: Option<f64>,
}

impl Debug for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Report")
            .field("position", &self.position)
            .field("duration", &self.duration)
            .finish_non_exhaustive()
    }
}

/// A call for the sender task.
#[derive(Debug)]
enum Outgoing {
    /// Reports where it is; the number is the task's count of reports so far.
    Report(Report, u64),
    /// Ends the Local session there; the answer goes back to the task, with whoever waits for
    /// it, if anyone.
    End(Report, Option<oneshot::Sender<Result<(), ApiError>>>),
    /// Nothing to tell: answers, through the task, once every call before it is answered
    /// (a report still queued then is dropped instead, as any is with a call after it).
    Settle(oneshot::Sender<Result<(), ApiError>>),
    /// Answers straight from the sender task once every call before it is answered; the task
    /// dropped its end before, so nothing is sent again.
    Drain(oneshot::Sender<()>),
}

/// The Bridge's answer to a call, back to the task. A report's (with its number) or an end's
/// names the Local session by its stream's path, which its `Debug` output leaves out.
enum Answer {
    Reported(Report, u64, Result<(), ApiError>),
    Ended(
        String,
        Result<(), ApiError>,
        Option<oneshot::Sender<Result<(), ApiError>>>,
    ),
    /// Every call before a [`Outgoing::Settle`] is answered or dropped.
    Settled(oneshot::Sender<Result<(), ApiError>>),
}

impl Debug for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reported(_, _, reported) => f.debug_tuple("Reported").field(reported).finish(),
            Self::Ended(_, ended, _) => f.debug_tuple("Ended").field(ended).finish(),
            Self::Settled(_) => f.write_str("Settled"),
        }
    }
}

/// The end of the Local session started last, until the Bridge answered it other than
/// `bridge_unreachable`.
struct Ending {
    /// The Item it played.
    item: ItemId,
    report: Report,
    /// Whether an attempt couldn't reach the Bridge: a later one is a retry.
    retried: bool,
    /// Whether an attempt is on its way.
    sending: bool,
}

impl LocalPlayback {
    /// Starts the task playing through `player`, taking its `events`, timing reports on
    /// `clock`, and giving up on a call to the Bridge after `call_timeout`. Must run within a
    /// Tokio runtime.
    pub fn new(
        player: Arc<dyn LocalPlayer>,
        events: mpsc::UnboundedReceiver<PlayerEvent>,
        clock: Arc<dyn Clock>,
        call_timeout: Duration,
    ) -> Self {
        let (commands, received) = mpsc::unbounded_channel();
        let (outgoing, to_send) = mpsc::unbounded_channel();
        let (answers, answered) = mpsc::unbounded_channel();
        let calls = Arc::new(AsyncMutex::new(()));
        let shared = Arc::new(Shared {
            player,
            now: Mutex::new(None),
            halted: Mutex::new(None),
        });
        let task = Task {
            shared: Arc::clone(&shared),
            clock,
            outgoing,
            next_report: None,
            reports: 0,
            unsent: None,
            ending: None,
            settling: 0,
        };
        tokio::spawn(task.run(received, events, answered));
        tokio::spawn(send_calls(
            to_send,
            answers,
            Arc::clone(&calls),
            call_timeout,
        ));
        Self {
            commands,
            shared,
            calls,
        }
    }

    /// Holds back calls to the Bridge, once the one on its way is answered, until the guard is
    /// dropped: for while calls would go out with another session's token. Those due meanwhile
    /// wait, and go out after.
    pub(crate) async fn hold_calls(&self) -> AsyncMutexGuard<'_, ()> {
        self.calls.lock().await
    }

    /// What plays now, if anything.
    pub fn status(&self) -> Option<LocalStatus> {
        let position = self.shared.player.position();
        self.shared.read(|now| LocalStatus {
            item: now.item.clone(),
            title: now.media.title.clone(),
            artist: now.media.artist.clone(),
            artwork_url: now.media.artwork_url.clone(),
            duration: now.media.duration,
            position,
            playing: now.playing,
            speed: now.media.speed,
            report_failed: now.report_failed.clone(),
        })
    }

    /// Whether something plays (or is paused).
    pub fn is_active(&self) -> bool {
        self.shared.read(|_| ()).is_some()
    }

    /// Whether Local playback stopped on its own since the App last asked
    /// ([`LocalPlayback::take_halted`]).
    pub fn has_halted(&self) -> bool {
        lock(&self.shared.halted).is_some()
    }

    /// Whether why Local playback stopped on its own, not yet taken, ends the session; a probe
    /// for tests that leaves it for [`LocalPlayback::take_halted`].
    #[doc(hidden)]
    pub fn halt_ends_session(&self) -> bool {
        lock(&self.shared.halted)
            .as_ref()
            .is_some_and(Halted::ends_session)
    }

    /// Why Local playback stopped on its own since the App last asked, if it did.
    pub fn take_halted(&self) -> Option<Halted> {
        lock(&self.shared.halted).take()
    }

    /// Loads `started`, the Bridge's answer to a start, from the Bridge at `bridge_url`, and
    /// plays it at `speed` from where the answer says; replaces what played without reporting
    /// on it, and forgets why Local playback last stopped on its own: an answer about an
    /// earlier Local session that comes later is dropped.
    pub async fn start(
        &self,
        started: api::LocalStart,
        bridge_url: &str,
        speed: Speed,
    ) -> Result<(), ApiError> {
        let artist = started.author.or(started.podcast);
        let now = Now {
            item: started.item,
            media: Media {
                url: format!("{bridge_url}{}", started.stream),
                start_at: started.start_at,
                title: started.title,
                artist,
                artwork_url: started.artwork.map(|path| format!("{bridge_url}{path}")),
                duration: started.duration,
                speed,
            },
            stream: started.stream,
            playing: true,
            interrupted: false,
            report_failed: None,
        };
        self.ask(|done| Command::Start(Box::new(now), done)).await
    }

    /// Pauses if it plays, else plays on; reports where it paused.
    pub async fn toggle(&self) -> Result<(), ApiError> {
        self.ask(Command::Toggle).await
    }

    /// Moves by `skip`, kept within the Item, and reports where to.
    pub async fn skip(&self, skip: LocalSkip) -> Result<(), ApiError> {
        self.ask(|done| Command::Skip(skip, done)).await
    }

    /// Plays at `speed` from now on, if something is loaded: at once if it plays, else once it
    /// plays on. It neither moves nor plays on, so nothing is reported. Answers whether
    /// something was loaded.
    pub async fn set_speed(&self, speed: Speed) -> Result<bool, ApiError> {
        self.ask(|done| Command::Speed(speed, done)).await
    }

    /// Ends Local playback: stops the player, then ends the Local session on the Bridge with
    /// where it stopped as the last report, and answers how that went. A report being sent
    /// finishes first; one still queued isn't sent. With nothing playing, waits until every
    /// call still on its way (an end at the end of the Item, say) is answered, then sends an
    /// end that couldn't reach the Bridge again and answers how that went, else `Ok`;
    /// [`LocalPlayback::take_halted`] then tells if an end nobody waited for failed. Either
    /// way answers `Err(Internal)` should the task, or the one sending its calls, be gone.
    pub async fn stop(&self) -> Result<(), ApiError> {
        self.ask(Command::Stop).await?
    }

    /// Has the end of Item `item`'s Local playback, if one is on its way or waits for the
    /// Bridge, land first, for an action about to write or read its Progress; answers how
    /// that went, else `Ok` at once. One that still can't reach the Bridge keeps waiting, sent
    /// again on the timer. Leaves anything playing, and any other Item's end, as they are.
    pub async fn land_end(&self, item: &ItemId) -> Result<(), ApiError> {
        self.ask(|answer| Command::Land(item.clone(), answer))
            .await?
    }

    /// Drops an end still waiting for the Bridge, never to be sent: its session is left.
    /// Call after [`LocalPlayback::stop`], which sends it one last time. Answers only once
    /// every call already handed to the sender (a retry the timer queued meanwhile) is
    /// answered, so none goes out after the session changes.
    pub async fn forget(&self) {
        let _ = self.ask(Command::Forget).await;
    }

    /// Asks `command` of the task, and waits until it says it's done.
    async fn ask<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, ApiError> {
        let (done, answered) = oneshot::channel();
        if self.commands.send(command(done)).is_ok()
            && let Ok(answer) = answered.await
        {
            return Ok(answer);
        }
        tracing::error!("the Local playback task is gone");
        Err(ApiError::Internal)
    }
}

/// What `mutex` guards, poisoned or not.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shared {
    /// What `read` makes of what plays, if anything.
    fn read<T>(&self, read: impl FnOnce(&Now) -> T) -> Option<T> {
        lock(&self.now).as_ref().map(read)
    }

    fn update(&self, change: impl FnOnce(&mut Now)) {
        if let Some(now) = lock(&self.now).as_mut() {
            change(now);
        }
    }

    fn set(&self, now: Option<Now>) {
        *lock(&self.now) = now;
    }

    /// Whether it plays; none if nothing is loaded.
    fn playing(&self) -> Option<bool> {
        self.read(|now| now.playing)
    }

    /// Keeps `halted` as why Local playback stopped, unless an earlier reason not yet taken
    /// says more: the first one, or one that ends the session.
    fn halted(&self, halted: Halted) {
        let mut kept = lock(&self.halted);
        if kept.is_none() || halted.ends_session() {
            *kept = Some(halted);
        }
    }
}

/// The task running Local playback.
struct Task {
    shared: Arc<Shared>,
    clock: Arc<dyn Clock>,
    /// Where calls to the Bridge go.
    outgoing: mpsc::UnboundedSender<Outgoing>,
    /// When the next report on the timer is due: while playing, or while paused with a
    /// position `unsent`.
    next_report: Option<Instant>,
    /// How many reports went to the sender task: the last one's number.
    reports: u64,
    /// Paused, where the last report said, which couldn't reach the Bridge: sent again when
    /// the timer is due.
    unsent: Option<f64>,
    /// The end of the Local session started last, until the Bridge answered it: sent again
    /// when the timer is due, and on [`Command::Stop`] with nothing playing.
    ending: Option<Ending>,
    /// How many [`Command::Stop`]s with nothing playing wait for their settle: meanwhile the
    /// timer leaves `ending` to them.
    settling: usize,
}

impl Task {
    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        mut events: mpsc::UnboundedReceiver<PlayerEvent>,
        mut answers: mpsc::UnboundedReceiver<Answer>,
    ) {
        loop {
            let due = self.next_report.map(|at| self.clock.sleep_until(at));
            let report_due = async {
                match due {
                    Some(due) => due.await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                command = commands.recv() => {
                    let Some(command) = command else {
                        break;
                    };
                    self.command(command);
                }
                Some(event) = events.recv() => self.event(event),
                Some(answer) = answers.recv() => self.answered(answer),
                () = report_due => self.due(),
            }
        }
        // The App is gone; so is what it played.
        self.shared.player.unload();
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Start(now, done) => {
                // Whatever stopped before is old news now. Defensive: `App::play_on_phone`
                // stops (or settles) and takes it first, so nothing is left here to drop.
                lock(&self.shared.halted).take();
                // The Bridge replaced its Local session: its end would find it gone.
                if self.ending.take().is_some() {
                    tracing::info!("a new start drops the end of the Local session before");
                }
                self.shared.player.load(&now.media);
                self.shared.set(Some(*now));
                self.schedule();
                let _ = done.send(());
            }
            Command::Toggle(done) => {
                self.toggle();
                let _ = done.send(());
            }
            Command::Skip(skip, done) => {
                self.skip(skip);
                let _ = done.send(());
            }
            Command::Speed(speed, done) => {
                let loaded = self.shared.playing().is_some();
                if loaded {
                    self.shared.player.set_speed(speed);
                    self.shared.update(|now| now.media.speed = speed);
                }
                let _ = done.send(loaded);
            }
            Command::Stop(answer) => {
                if self.shared.playing().is_some() {
                    let position = self.shared.player.pause();
                    self.end_at(position, Some(answer));
                } else {
                    self.settling += 1;
                    self.send(Outgoing::Settle(answer));
                }
            }
            Command::Land(item, answer) => {
                if self
                    .ending
                    .as_ref()
                    .is_some_and(|ending| ending.item == item)
                {
                    self.settling += 1;
                    self.send(Outgoing::Settle(answer));
                } else {
                    let _ = answer.send(Ok(()));
                }
            }
            Command::Forget(done) => {
                if self.ending.take().is_some() {
                    tracing::info!("the session is left: its Local session's end is dropped");
                }
                self.send(Outgoing::Drain(done));
            }
        }
    }

    fn event(&mut self, event: PlayerEvent) {
        tracing::debug!(?event, "Local player event");
        let Some((playing, interrupted, duration)) = self
            .shared
            .read(|now| (now.playing, now.interrupted, now.media.duration))
        else {
            return;
        };
        match event {
            PlayerEvent::Play => self.play(),
            PlayerEvent::Pause => self.pause(),
            PlayerEvent::Toggle => self.toggle(),
            PlayerEvent::Skip(skip) => self.skip(skip),
            PlayerEvent::InterruptionBegan if playing => {
                self.pause();
                self.shared.update(|now| now.interrupted = true);
            }
            PlayerEvent::InterruptionBegan => {}
            PlayerEvent::InterruptionEnded { resume } => {
                if resume && interrupted {
                    self.play();
                }
                self.shared.update(|now| now.interrupted = false);
            }
            PlayerEvent::Ended => {
                let end = duration.unwrap_or_else(|| self.shared.player.position());
                self.end_at(end, None);
            }
            PlayerEvent::Failed => {
                tracing::warn!("the Local player can't play the stream; ending Local playback");
                let position = self.shared.player.position();
                self.end_at(position, None);
                self.shared.halted(Halted::PlayerFailed);
            }
        }
    }

    /// Takes the Bridge's answer to a call: a report's on the Local session that plays now
    /// (one on another, sent before a new start, is old news), an end's ([`Task::ended`]).
    fn answered(&mut self, answer: Answer) {
        let (report, number, reported) = match answer {
            Answer::Settled(answer) => {
                // An end another stop sent after this settle: answer once it is answered too.
                if self.ending.as_ref().is_some_and(|ending| ending.sending) {
                    self.send(Outgoing::Settle(answer));
                    return;
                }
                self.settling -= 1;
                // Every call before is answered: one end waiting goes out once more.
                if let Some(answer) = self.end_again(Some(answer)) {
                    let _ = answer.send(Ok(()));
                }
                return;
            }
            Answer::Ended(stream, ended, answer) => {
                self.ended(&stream, ended, answer);
                return;
            }
            Answer::Reported(report, number, reported) => (report, number, reported),
        };
        // A report sent before Stop can answer with nothing playing, or, in a race, after the
        // next start: Stop's own answer doesn't wait for the task to take this one. The
        // settle in `App::play_on_phone` closes that race only when nothing played.
        if self.shared.read(|now| now.stream == report.stream) != Some(true) {
            return;
        }
        match reported {
            Err(
                error @ (ApiError::ApiKeyRejected
                | ApiError::SessionInvalid
                | ApiError::NoLocalSession),
            ) => {
                tracing::info!(
                    %error,
                    "the Local session is gone on the Bridge; stopping Local playback"
                );
                self.halt();
                self.shared.halted(Halted::Api(error));
            }
            reported => {
                // Paused, nothing newer sent since: try again on the timer.
                if reported == Err(ApiError::BridgeUnreachable)
                    && number == self.reports
                    && self.shared.playing() == Some(false)
                {
                    self.unsent = Some(report.position);
                    self.schedule();
                }
                self.shared.update(|now| now.report_failed = reported.err());
            }
        }
    }

    /// Takes the Bridge's answer to the end of the Local session whose stream's path is
    /// `stream`, handing it to `answer` if given: keeps the end to send again if it couldn't
    /// reach the Bridge, unless dropped meanwhile; else it's settled.
    fn ended(
        &mut self,
        stream: &str,
        ended: Result<(), ApiError>,
        answer: Option<oneshot::Sender<Result<(), ApiError>>>,
    ) {
        let ending = self
            .ending
            .as_mut()
            .filter(|ending| ending.report.stream == stream);
        let ended = match (ending, ended) {
            // Dropped meanwhile (another start, the session left): nothing to keep.
            (None, ended) => ended,
            (Some(ending), Err(ApiError::BridgeUnreachable)) => {
                ending.sending = false;
                let first = !std::mem::replace(&mut ending.retried, true);
                self.schedule();
                if answer.is_none() && first {
                    self.shared.halted(Halted::Api(ApiError::BridgeUnreachable));
                }
                Err(ApiError::BridgeUnreachable)
            }
            (Some(ending), ended) => {
                let ended = match ended {
                    Err(ApiError::NoLocalSession) if ending.retried => {
                        tracing::info!("the Local session had ended: an earlier end landed");
                        Ok(())
                    }
                    ended => ended,
                };
                self.ending = None;
                if ended.is_ok() {
                    // Said while it waited; no longer true.
                    let mut halted = lock(&self.shared.halted);
                    if *halted == Some(Halted::Api(ApiError::BridgeUnreachable)) {
                        *halted = None;
                    }
                } else if let (None, Err(error)) = (&answer, &ended) {
                    self.shared.halted(Halted::Api(error.clone()));
                }
                ended
            }
        };
        if let Some(answer) = answer {
            let _ = answer.send(ended);
        }
    }

    /// The timer is due: reports where it plays, and goes on; paused, sends again the position
    /// `unsent`, if still there, or an end that couldn't reach the Bridge, unless a stop
    /// settling sends it.
    fn due(&mut self) {
        if self.shared.playing() == Some(true) {
            self.schedule();
            self.report(self.shared.player.position());
        } else {
            self.next_report = None;
            if let Some(position) = self.unsent {
                self.report(position);
            } else if self.settling == 0 {
                self.end_again(None);
            }
        }
    }

    /// Sends the end waiting for the Bridge again, its answer to `answer` if given, unless
    /// none waits or it is on its way; then hands `answer` back.
    fn end_again(
        &mut self,
        answer: Option<oneshot::Sender<Result<(), ApiError>>>,
    ) -> Option<oneshot::Sender<Result<(), ApiError>>> {
        let Some(ending) = self.ending.as_mut().filter(|ending| !ending.sending) else {
            return answer;
        };
        ending.sending = true;
        let report = ending.report.clone();
        self.send(Outgoing::End(report, answer));
        None
    }

    /// Reports on the timer again in [`REPORT_EVERY`].
    fn schedule(&mut self) {
        self.next_report = Some(self.clock.now() + REPORT_EVERY);
    }

    fn toggle(&mut self) {
        if self.shared.playing() == Some(true) {
            self.pause();
        } else {
            self.play();
        }
    }

    /// Plays on, if paused.
    fn play(&mut self) {
        if self.shared.playing() == Some(false) {
            self.shared.player.play();
            self.shared.update(|now| now.playing = true);
            self.schedule();
        }
    }

    /// Pauses, if it plays, and reports where. Either way, an interruption's end no longer
    /// resumes: a pause the person asked for, also after playing during the interruption,
    /// comes first.
    fn pause(&mut self) {
        let playing = self.shared.playing() == Some(true);
        self.shared.update(|now| {
            now.interrupted = false;
            now.playing = false;
        });
        if playing {
            let position = self.shared.player.pause();
            self.next_report = None;
            self.report(position);
        }
    }

    fn skip(&mut self, skip: LocalSkip) {
        let Some((playing, duration)) = self.shared.read(|now| (now.playing, now.media.duration))
        else {
            return;
        };
        let mut target = (self.shared.player.position() + f64::from(skip.seconds())).max(0.0);
        if let Some(duration) = duration {
            target = target.min(duration);
        }
        self.shared.player.seek(target);
        if playing {
            self.schedule();
        }
        self.report(target);
    }

    /// Ends Local playback at `position`: stops the player, and has its Local session end
    /// with that as the last report, its answer going to `answer` if given.
    fn end_at(&mut self, position: f64, answer: Option<oneshot::Sender<Result<(), ApiError>>>) {
        let Some((report, item)) = self
            .report_at(position)
            .zip(self.shared.read(|now| now.item.clone()))
        else {
            if let Some(answer) = answer {
                let _ = answer.send(Ok(()));
            }
            return;
        };
        self.halt();
        self.ending = Some(Ending {
            item,
            report: report.clone(),
            retried: false,
            sending: true,
        });
        self.send(Outgoing::End(report, answer));
    }

    /// Stops the player and forgets what played, without telling the Bridge.
    fn halt(&mut self) {
        self.shared.player.unload();
        self.shared.set(None);
        self.next_report = None;
        self.unsent = None;
    }

    /// Has `position` reported, if something plays; nothing older is sent again.
    fn report(&mut self, position: f64) {
        if let Some(report) = self.report_at(position) {
            self.unsent = None;
            self.reports += 1;
            self.send(Outgoing::Report(report, self.reports));
        }
    }

    /// Hands `call` to the sender task; should that be gone, says so as its answer would.
    fn send(&self, call: Outgoing) {
        let Err(mpsc::error::SendError(call)) = self.outgoing.send(call) else {
            return;
        };
        tracing::error!("the Local playback sender task is gone; the Bridge isn't told");
        match call {
            Outgoing::Report(..) => self
                .shared
                .update(|now| now.report_failed = Some(ApiError::Internal)),
            Outgoing::End(_, Some(answer)) | Outgoing::Settle(answer) => {
                let _ = answer.send(Err(ApiError::Internal));
            }
            Outgoing::End(_, None) => self.shared.halted(Halted::Api(ApiError::Internal)),
            // Nothing can go out any more.
            Outgoing::Drain(done) => {
                let _ = done.send(());
            }
        }
    }

    /// `position` as a report on what plays, if anything.
    fn report_at(&self, position: f64) -> Option<Report> {
        self.shared.read(|now| Report {
            stream: now.stream.clone(),
            position,
            duration: now.media.duration,
        })
    }
}

/// Sends the calls `outgoing` brings to the Bridge, one at a time, each within
/// `call_timeout` and holding `calls`, and hands the answers on: to `answers`, or to whoever
/// waits for an end. A report still queued when anything comes after it isn't sent.
async fn send_calls(
    mut outgoing: mpsc::UnboundedReceiver<Outgoing>,
    answers: mpsc::UnboundedSender<Answer>,
    calls: Arc<AsyncMutex<()>>,
    call_timeout: Duration,
) {
    let mut queued = VecDeque::new();
    loop {
        if queued.is_empty() {
            let Some(call) = outgoing.recv().await else {
                return;
            };
            queued.push_back(call);
        }
        while let Ok(call) = outgoing.try_recv() {
            queued.push_back(call);
        }
        let Some(call) = queued.pop_front() else {
            continue;
        };
        match call {
            // Something newer comes after it.
            Outgoing::Report(..) if !queued.is_empty() => {}
            Outgoing::Report(report, number) => {
                let _calls = calls.lock().await;
                let call =
                    api::report_local(report.stream.clone(), report.position, report.duration);
                let reported = send(call_timeout, "report", &report, call).await;
                let _ = answers.send(Answer::Reported(report, number, reported));
            }
            Outgoing::End(report, answer) => {
                let _calls = calls.lock().await;
                let call = api::end_local(report.stream.clone(), report.position, report.duration);
                let ended = send(call_timeout, "end", &report, call).await;
                let _ = answers.send(Answer::Ended(report.stream, ended, answer));
            }
            // Through the task, so it took every answer before this one first.
            Outgoing::Settle(answer) => {
                let _ = answers.send(Answer::Settled(answer));
            }
            Outgoing::Drain(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Makes `call`, which tells the Bridge `report` (a `what`, for the log), within
/// `call_timeout`.
async fn send(
    call_timeout: Duration,
    what: &'static str,
    report: &Report,
    call: impl Future<Output = Result<(), ApiError>>,
) -> Result<(), ApiError> {
    let sent = crate::client::bridge_call(call_timeout, call).await;
    if let Err(error) = &sent {
        tracing::warn!(
            %error,
            what,
            position = report.position,
            "Local playback's position not reported"
        );
    }
    sent
}

#[cfg(test)]
mod tests {
    use clock::ManualClock;

    use super::*;

    #[derive(Debug)]
    struct NoPlayer;

    impl LocalPlayer for NoPlayer {
        fn load(&self, _: &Media) {}
        fn play(&self) {}
        fn pause(&self) -> f64 {
            0.0
        }
        fn seek(&self, _: f64) {}
        fn set_speed(&self, _: Speed) {}
        fn unload(&self) {}
        fn position(&self) -> f64 {
            0.0
        }
    }

    /// A task with nothing playing and an end waiting for the Bridge, and what it hands the
    /// sender task.
    fn with_an_end_waiting() -> (Task, mpsc::UnboundedReceiver<Outgoing>) {
        let (outgoing, sent) = mpsc::unbounded_channel();
        let task = Task {
            shared: Arc::new(Shared {
                player: Arc::new(NoPlayer),
                now: Mutex::new(None),
                halted: Mutex::new(None),
            }),
            clock: Arc::new(ManualClock::new()),
            outgoing,
            next_report: None,
            reports: 0,
            unsent: None,
            ending: Some(Ending {
                item: ItemId {
                    library_item: "item".to_owned(),
                    episode: None,
                },
                report: Report {
                    stream: "/stream".to_owned(),
                    position: 30.0,
                    duration: None,
                },
                retried: true,
                sending: false,
            }),
            settling: 0,
        };
        (task, sent)
    }

    fn settle(
        sent: &mut mpsc::UnboundedReceiver<Outgoing>,
    ) -> oneshot::Sender<Result<(), ApiError>> {
        match sent.try_recv() {
            Ok(Outgoing::Settle(answer)) => answer,
            other => panic!("not a settle: {other:?}"),
        }
    }

    fn end(sent: &mut mpsc::UnboundedReceiver<Outgoing>) -> oneshot::Sender<Result<(), ApiError>> {
        match sent.try_recv() {
            Ok(Outgoing::End(_, Some(answer))) => answer,
            other => panic!("not an end with a waiter: {other:?}"),
        }
    }

    /// The timer due between a stop's settle and its answer leaves the end to the stop: sent
    /// once, and the stop answers only once the Bridge answered it.
    #[test]
    fn a_stop_answers_only_once_the_end_waiting_is_answered() {
        let (mut task, mut sent) = with_an_end_waiting();
        let (stop, mut stopped) = oneshot::channel();
        task.command(Command::Stop(stop));
        task.due();
        let settled = settle(&mut sent);
        assert!(
            sent.try_recv().is_err(),
            "an end before the settle is answered"
        );

        task.answered(Answer::Settled(settled));
        let ended = end(&mut sent);
        assert!(sent.try_recv().is_err());
        assert!(stopped.try_recv().is_err(), "answered before the end was");

        task.answered(Answer::Ended("/stream".to_owned(), Ok(()), Some(ended)));
        assert_eq!(stopped.try_recv(), Ok(Ok(())));
    }

    /// A retry the timer queued after the stop's answer, before the forget, stays ahead of the
    /// forget: the forget answers only once the sender drained it, and nothing is retried after.
    #[tokio::test]
    async fn forgetting_waits_for_a_retry_already_queued() {
        let (mut task, mut sent) = with_an_end_waiting();
        task.due();
        let (forget, mut forgotten) = oneshot::channel();
        task.command(Command::Forget(forget));
        assert!(
            forgotten.try_recv().is_err(),
            "forgotten before the retry queued ahead was drained"
        );
        let (retry, drain) = (sent.try_recv().unwrap(), sent.try_recv().unwrap());
        assert!(matches!(retry, Outgoing::End(_, None)), "{retry:?}");
        assert!(matches!(drain, Outgoing::Drain(_)), "{drain:?}");
        task.due();
        assert!(sent.try_recv().is_err(), "retried after the forget");

        // The sender, held back as during a call: the forget waits for the retry ahead of it.
        let (to_sender, outgoing) = mpsc::unbounded_channel();
        let (answers, mut answered) = mpsc::unbounded_channel();
        let calls = Arc::new(AsyncMutex::new(()));
        let held = calls.clone().lock_owned().await;
        tokio::spawn(send_calls(
            outgoing,
            answers,
            calls,
            Duration::from_millis(100),
        ));
        to_sender.send(retry).unwrap();
        to_sender.send(drain).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            forgotten.try_recv().is_err(),
            "forgotten while the retry is held"
        );
        assert!(answered.try_recv().is_err());
        drop(held);
        forgotten.await.unwrap();
        assert!(
            matches!(answered.try_recv(), Ok(Answer::Ended(..))),
            "the retry wasn't answered before the forget"
        );
    }

    /// A second stop settling behind the end the first one sent answers only after that end,
    /// then sends it once more should it not have reached the Bridge.
    #[test]
    fn a_second_stop_waits_for_the_end_the_first_one_sent() {
        let (mut task, mut sent) = with_an_end_waiting();
        let (first, mut first_stopped) = oneshot::channel();
        let (second, mut second_stopped) = oneshot::channel();
        task.command(Command::Stop(first));
        task.command(Command::Stop(second));
        let (first_settled, second_settled) = (settle(&mut sent), settle(&mut sent));

        task.answered(Answer::Settled(first_settled));
        let first_ended = end(&mut sent);
        task.answered(Answer::Settled(second_settled));
        let second_settled = settle(&mut sent);
        assert!(
            second_stopped.try_recv().is_err(),
            "answered before the end was"
        );

        let unreachable = Err(ApiError::BridgeUnreachable);
        task.answered(Answer::Ended(
            "/stream".to_owned(),
            unreachable.clone(),
            Some(first_ended),
        ));
        assert_eq!(first_stopped.try_recv(), Ok(unreachable.clone()));
        task.answered(Answer::Settled(second_settled));
        let second_ended = end(&mut sent);
        assert!(second_stopped.try_recv().is_err());

        task.answered(Answer::Ended(
            "/stream".to_owned(),
            unreachable.clone(),
            Some(second_ended),
        ));
        assert_eq!(second_stopped.try_recv(), Ok(unreachable));
        assert!(sent.try_recv().is_err());
    }
}

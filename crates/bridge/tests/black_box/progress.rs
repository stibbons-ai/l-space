//! Handoff supervision between App API calls: while a Group plays a Handoff, its Progress is
//! written for the starter about every 30 seconds; played to the end of its Item, it is
//! written Finished there and the Handoff ends; a start replacing a Handoff writes the
//! replaced one's Progress first. Against the seeded Audiobookshelf (read back with each
//! user's own key) and `sonos-fake` players, with the Bridge following the household's manual
//! clock through its test-only clock hook, so time moves only when a test advances it.
//!
//! A supervisor visits its Group one visit after another, so a read a test waits for comes
//! after any earlier one of the same supervisor: counting reads once an expected one arrived
//! shows whether others came before it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use api::{ItemId, Session, Skip, TransportState};
use sonos::Sonos;
use sonos_fake::{FakeTrack, Fault, Household, PlayerId};

use test_support::audiobookshelf::{AbsUser, Audiobookshelf, EPISODE_DURATIONS};
use test_support::bridge::{
    GROUP_FAILED, GroupControl, NO_HANDOFF, SESSION_INVALID, SONOS_UNREACHABLE, TestBridge,
    clock_toml, home_with_sonos_toml,
};
use test_support::{WITHIN, eventually};

use crate::library_proxy::{HeldAnswer, HeldRequest, LibraryProxy};

/// The SOAP action a Bridge reads a Group's transport state with, as `sonos-fake` records it.
const READ: &str = "AVTransport#GetTransportInfo";

/// The SOAP action a Bridge reads a Group's position with, alongside [`READ`].
const READ_POSITION: &str = "AVTransport#GetPositionInfo";

/// How long a start may take in all, in the Bridge (`START_TIME`).
const START_TIME: Duration = Duration::from_secs(14);

/// A household of Kitchen and Office, a Bridge searching it and following its clock, with the
/// shared Audiobookshelf as its Library Server (or a proxy in front of it), and two users
/// logged in: Alice, who starts Handoffs, and Bob, who controls them or starts his own.
struct Setup {
    abs: Arc<Audiobookshelf>,
    household: Household,
    clock: clock::ManualClock,
    kitchen: PlayerId,
    office: PlayerId,
    bridge: TestBridge,
    alice: AbsUser,
    alices: Session,
    bob: AbsUser,
    bobs: Session,
}

async fn setup() -> Setup {
    let abs = Audiobookshelf::shared();
    let url = abs.base_url().to_owned();
    setup_on(abs, &url, true).await
}

/// As [`setup`], with every GENA subscription refused from before the Bridge starts: no
/// lease, so no notification or fresh lease's snapshot ever wakes the Bridge.
async fn setup_without_subscriptions() -> Setup {
    let abs = Audiobookshelf::shared();
    let url = abs.base_url().to_owned();
    setup_on(abs, &url, false).await
}

/// As [`setup`], with the Library Server at `url` (a proxy in front of `abs`), the household
/// granting GENA subscriptions only if `subscriptions`.
async fn setup_on(abs: Arc<Audiobookshelf>, url: &str, subscriptions: bool) -> Setup {
    let (household, clock) = Household::with_manual_clock();
    household.set_event_clock(Arc::new(clock.clone()));
    household.reject_subscriptions(!subscriptions);
    let kitchen = household.add_player("Kitchen");
    let office = household.add_player("Office");
    let config = format!(
        "{}{}",
        home_with_sonos_toml(url, household.ssdp()),
        clock_toml(household.clock_address())
    );
    let bridge = TestBridge::start(&config);
    let (alice, bob) = (abs.new_user().await, abs.new_user().await);
    let alices = bridge.api().login(url, &alice.api_key.key).await;
    let bobs = bridge.api().login(url, &bob.api_key.key).await;
    Setup {
        abs,
        household,
        clock,
        kitchen,
        office,
        bridge,
        alice,
        alices,
        bob,
        bobs,
    }
}

/// A [`LibraryProxy`] in front of the shared Audiobookshelf, and a [`Setup`] on it.
async fn setup_with_proxy() -> (LibraryProxy, Setup) {
    let abs = Audiobookshelf::shared();
    let proxy = LibraryProxy::to(abs.base_url()).await;
    let setup = setup_on(abs, &proxy.url(), true).await;
    (proxy, setup)
}

impl Setup {
    /// Episode `n` (0-based) of the seeded podcast: 600, 900 and 3960 seconds long.
    fn episode(&self, n: usize) -> ItemId {
        self.abs.seeded().episode(n)
    }

    /// `session`'s user starts `item` on Kitchen, which plays it to its end, `length` seconds
    /// in, if given; waits until Kitchen fetched the stream.
    async fn start(&self, session: &Session, item: &ItemId, length: Option<f64>) {
        if let Some(length) = length {
            let length = Duration::from_secs_f64(length);
            self.household.set_url_length(&self.kitchen, length);
        }
        let kitchen = self.kitchen.uuid();
        self.bridge
            .api()
            .start_handoff(session, item, kitchen)
            .await;
        self.household.fetched(&self.kitchen).await;
    }

    /// Moves time on by `seconds`, and waits until the Bridge has seen it.
    async fn advance(&self, seconds: u64) {
        self.clock.advance(Duration::from_secs(seconds));
        self.household.clock_followed().await;
    }

    /// Moves time on by `seconds`, and waits until the Bridge read Kitchen afterwards: both of
    /// its reads arrived, so Kitchen answered them as of then, whenever time moves on next.
    async fn advance_and_read(&self, seconds: u64) {
        let before = (self.asked(READ), self.asked(READ_POSITION));
        self.advance(seconds).await;
        let read = async || self.asked(READ) > before.0 && self.asked(READ_POSITION) > before.1;
        eventually("the Bridge never read Kitchen", WITHIN, read).await;
    }

    /// Moves time on by `seconds`, and waits until the Bridge read Kitchen afterwards and was
    /// done with what it read ([`Self::settle`]).
    async fn advance_and_settle(&self, seconds: u64) {
        self.advance_and_read(seconds).await;
        self.settle().await;
    }

    /// Moves time on by `seconds`, one second at a time, waiting each time until the Bridge
    /// read Kitchen afterwards: as real time passes near the end of an Item, where the Bridge
    /// reads the Group every second.
    async fn read_every_second(&self, seconds: u64) {
        for _ in 0..seconds {
            self.advance_and_read(1).await;
        }
    }

    /// Waits until whatever the Bridge does holding Kitchen's turn is done: Bob sets Kitchen's
    /// volume to what it is, which changes nothing, once he has the turn.
    async fn settle(&self) {
        let volume = self.household.volume(&self.kitchen);
        let kitchen = self.kitchen.uuid();
        let api = self.bridge.api();
        assert_eq!(
            api.set_group_volume(&self.bobs, kitchen, volume).await,
            volume
        );
    }

    /// Delivers a distinct household hint and waits for the callback to accept it. Tests using
    /// this seam drop fake notifications so its explicit sequence cannot race their publisher.
    async fn hint(&self, offset: u32) {
        let (sid, seq) = self.household.transport_subscription(&self.office).unwrap();
        let response = reqwest::Client::new()
            .request(
                reqwest::Method::from_bytes(b"NOTIFY").unwrap(),
                format!("{}/sonos/events", self.bridge.url()),
            )
            .header("NT", "upnp:event")
            .header("NTS", "upnp:propchange")
            .header("SID", sid)
            .header("SEQ", seq.wrapping_add(offset).to_string())
            .body(format!(
                r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><ZoneGroupState>hint-{offset}</ZoneGroupState></e:property></e:propertyset>"#
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
    }

    /// Defence in depth that nothing supervises Kitchen any more: Bob starts a witness Handoff
    /// on Office, time moves on to its first tick, and once the witness's Progress is written
    /// and Kitchen's turn is free, Kitchen must not have been read since. It catches a Kitchen
    /// supervisor that reads Kitchen by that tick and before the witness's write lands; it
    /// doesn't prove there is none: a supervisor is a task of its own, which the witness's
    /// write and the turn don't order (one still checking a key before taking the turn could
    /// read later), and a supervisor of a Handoff no longer stored stops before reading.
    async fn assert_kitchen_unsupervised(&self) {
        let reads = self.asked(READ);
        let witness = self.episode(2);
        let office = self.office.uuid();
        let api = self.bridge.api();
        api.start_handoff(&self.bobs, &witness, office).await;
        self.household.fetched(&self.office).await;
        self.advance(30).await;
        self.wait_for_progress(&self.bob, &witness, (30.0, false))
            .await;
        self.settle().await;
        assert_eq!(self.asked(READ), reads);
    }

    /// `user`'s Progress in `item`, read from Audiobookshelf with their own key:
    /// `(currentTime, isFinished)`, if any.
    async fn progress(&self, user: &AbsUser, item: &ItemId) -> Option<(f64, bool)> {
        self.abs.item_progress(user, item).await
    }

    /// Records `user`'s Progress in `item` in Audiobookshelf, as their own player would.
    async fn set_progress(&self, user: &AbsUser, item: &ItemId, current_time: f64, done: bool) {
        let abs = &self.abs;
        abs.set_item_progress(user, item, current_time, done).await;
    }

    /// Waits until `user`'s Progress in `item` is `expected`.
    async fn wait_for_progress(&self, user: &AbsUser, item: &ItemId, expected: (f64, bool)) {
        let what = format!("Progress never became {expected:?}");
        eventually(&what, WITHIN, async || {
            self.progress(user, item).await == Some(expected)
        })
        .await;
    }

    /// How many Handoffs are listed.
    async fn handoffs(&self) -> usize {
        self.bridge.api().handoffs(&self.bobs).await.len()
    }

    /// Waits until no Handoff is listed.
    async fn wait_until_no_handoff(&self) {
        let ended = async || self.handoffs().await == 0;
        eventually("the Handoff never ended", WITHIN, ended).await;
    }

    /// How often Kitchen was sent SOAP action `action`.
    fn asked(&self, action: &str) -> usize {
        self.household.asked(&self.kitchen, action)
    }

    /// Bob pauses Kitchen.
    async fn pause(&self) {
        let kitchen = self.kitchen.uuid();
        let paused = self.bridge.api().pause_group(&self.bobs, kitchen).await;
        assert_eq!(paused.state, TransportState::Paused);
    }

    /// Bob resumes Kitchen.
    async fn resume(&self) {
        let kitchen = self.kitchen.uuid();
        let resumed = self.bridge.api().resume_group(&self.bobs, kitchen).await;
        assert_eq!(resumed.state, TransportState::Playing);
    }

    /// Alice's Handoff of episode 0 (600 seconds) on Kitchen, played to its end, where Kitchen
    /// stopped at 600 seconds, and its Finished write failed, the first of the `failures`
    /// Progress writes the Library Server fails from then on; 605 seconds in.
    async fn ended_with_finished_failing(&self, proxy: &LibraryProxy, failures: usize) {
        let episode = self.episode(0);
        self.start(&self.alices, &episode, Some(EPISODE_DURATIONS[0]))
            .await;
        self.advance(590).await;
        self.wait_for_progress(&self.alice, &episode, (590.0, false))
            .await;
        self.advance_and_read(5).await;
        proxy.fail_progress_writes(failures);
        self.read_every_second(5).await;
        let failed = async || proxy.progress_writes_failed() == 1;
        eventually("the Finished write never came", WITHIN, failed).await;
        self.advance(5).await;
        self.settle().await;
    }
}

#[tokio::test]
async fn a_playing_handoff_writes_the_starters_progress_every_30_seconds() {
    // Without GENA leases: no hint reconciles Kitchen between the reads counted here.
    let abs = Audiobookshelf::shared();
    let proxy = LibraryProxy::to(abs.base_url()).await;
    let setup = setup_on(abs, &proxy.url(), false).await;
    let episode = setup.episode(0);
    let before = setup.asked(READ);
    setup.start(&setup.alices, &episode, None).await;
    // The supervisor's reconciliation after the start reads Kitchen; once it let go of
    // Kitchen's turn, the count is taken, at simulated second 0.
    eventually("the start was never reconciled", WITHIN, async || {
        setup.asked(READ) > before
    })
    .await;
    setup.settle().await;
    let reads = setup.asked(READ);

    // Not before 30 seconds: then once, with a single read of Kitchen. The supervisor writes
    // one write after another, so once the one at 30 arrived, any earlier one had too.
    setup.advance(29).await;
    setup.settle().await;
    setup.advance(1).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.settle().await;
    assert_eq!(proxy.progress_writes(), 1);
    assert_eq!(setup.asked(READ), reads + 1);
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (60.0, false))
        .await;

    // Paused, nothing is written: Alice's own player moves her Progress meanwhile, and it
    // stays as that left it.
    setup.pause().await;
    setup
        .set_progress(&setup.alice, &episode, 42.0, false)
        .await;
    setup.advance_and_settle(60).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((42.0, false))
    );
}

#[tokio::test]
async fn a_resume_from_the_app_has_the_next_tick_write() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(300).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (300.0, false))
        .await;

    // Paused, Kitchen is found so at the next tick; resumed from the App, it plays on from
    // 300 seconds, and the tick after has its Progress written.
    setup.pause().await;
    setup.advance_and_settle(30).await;
    setup.resume().await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (330.0, false))
        .await;
}

#[tokio::test]
async fn a_resume_from_outside_the_app_has_the_next_tick_write() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;

    // Paused from the App at 30 seconds, Kitchen is found so at the tick at 60; resumed from
    // the Sonos app, it plays on from 30 seconds, and the tick at 90 has its Progress
    // written: 60 seconds, where Kitchen is then (time stands still from there).
    setup.pause().await;
    setup.advance_and_settle(30).await;
    let sonos_app = sonos::Upnp::start(setup.household.ssdp(), Arc::new(clock::SystemClock));
    sonos_app
        .resume(setup.kitchen.uuid())
        .await
        .expect("resume from the Sonos app");
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (60.0, false))
        .await;
    assert_eq!(
        setup.household.position(&setup.kitchen),
        Duration::from_secs(60)
    );
}

#[tokio::test]
async fn a_household_hint_cannot_consume_an_externally_resumed_cadence_write() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.pause().await;
    setup.advance_and_settle(30).await;
    let sonos_app = sonos::Upnp::start(setup.household.ssdp(), Arc::new(clock::SystemClock));
    sonos_app.resume(setup.kitchen.uuid()).await.unwrap();
    setup.household.drop_notifications(true);
    let mut held = setup
        .household
        .hold_next_call(&setup.kitchen, "GetPositionInfo");
    setup.advance(30).await;
    held.arrived().await;
    // The hint has reached the Bridge before the unchecked cadence read can return.
    setup.hint(0).await;
    held.release();
    setup
        .wait_for_progress(&setup.alice, &episode, (60.0, false))
        .await;
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn a_skip_while_a_cadence_write_is_on_its_way_goes_after_it() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;

    // The tick at 30 seconds writes 30, held at the Library Server.
    let held = proxy.hold_next_progress_write();
    let writes = proxy.progress_writes();
    setup.advance(30).await;
    let arrived = async || proxy.progress_writes() > writes;
    eventually("the cadence write never came", WITHIN, arrived).await;

    // Bob skips 15 seconds back meanwhile. The held write is let through half a second after
    // his skip was sent (time for a skip that didn't wait for it to be done, well within the
    // time the Bridge gives that write and a skip's wait for its turn) and lands; the skip,
    // which waited for it, goes from 30 to 15 and writes that. Time stands still, so Kitchen
    // stays at 15.
    let api = setup.bridge.api();
    let back = api.skip_group(&setup.bobs, setup.kitchen.uuid(), Skip::Back15);
    let release = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        held.release().await;
    };
    let (skipped, ()) = tokio::join!(back, release);
    assert_eq!(skipped.position, Some(15.0));
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((15.0, false))
    );
    assert_eq!(
        setup.household.position(&setup.kitchen),
        Duration::from_secs(15)
    );
}

#[tokio::test]
async fn reaching_the_end_of_the_item_sets_finished_and_the_group_stops() {
    let setup = setup().await;
    let episode = setup.episode(0);
    let length = EPISODE_DURATIONS[0];
    setup.start(&setup.alices, &episode, Some(length)).await;
    setup.advance(590).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (590.0, false))
        .await;

    // Near the end, the Bridge reads Kitchen every second; it plays on to the end of the
    // episode and stops there.
    setup.advance_and_read(5).await;
    setup.read_every_second(5).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (length, true))
        .await;
    setup.wait_until_no_handoff().await;
    let groups = setup.bridge.api().groups(&setup.bobs).await;
    let kitchen = groups.iter().find(|group| group.name == "Kitchen").unwrap();
    assert_eq!(
        (kitchen.state, &kitchen.handoff),
        (Some(TransportState::Stopped), &None)
    );
    // Nothing else was started on it, and nothing supervises it any more.
    assert_eq!(setup.asked("AVTransport#SetAVTransportURI"), 1);
    assert_eq!(setup.asked("AVTransport#Play"), 1);
    setup.assert_kitchen_unsupervised().await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "STOPPED");
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((length, true))
    );
}

#[tokio::test]
async fn a_skip_to_the_end_of_the_item_sets_finished_before_the_next_tick() {
    let setup = setup().await;
    let episode = setup.episode(0);
    let length = EPISODE_DURATIONS[0];
    setup.start(&setup.alices, &episode, Some(length)).await;
    setup.advance(570).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (570.0, false))
        .await;

    // Bob skips Kitchen to the end of the episode, where it stops; the Bridge, told so, finds
    // it stopped there within seconds, well before the next tick at 600.
    let kitchen = setup.kitchen.uuid();
    let skipped = setup
        .bridge
        .api()
        .skip_group(&setup.bobs, kitchen, Skip::Forward30)
        .await;
    assert_eq!(skipped.position, Some(length));
    for _ in 0..5 {
        setup.advance(1).await;
    }
    setup
        .wait_for_progress(&setup.alice, &episode, (length, true))
        .await;
    setup.wait_until_no_handoff().await;
}

#[tokio::test]
async fn an_item_whose_length_only_the_group_tells_ends_at_its_end() {
    let (proxy, setup) = setup_with_proxy().await;
    proxy.hide_lengths();
    let episode = setup.episode(0);
    let length = EPISODE_DURATIONS[0];
    setup.start(&setup.alices, &episode, Some(length)).await;
    setup.advance(590).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (590.0, false))
        .await;

    setup.advance_and_read(5).await;
    setup.read_every_second(5).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (length, true))
        .await;
    setup.wait_until_no_handoff().await;
}

#[tokio::test]
async fn a_handoff_started_mid_item_writes_absolute_positions_and_finishes_at_the_end() {
    let setup = setup().await;
    let episode = setup.episode(0);
    let length = EPISODE_DURATIONS[0];
    setup
        .set_progress(&setup.alice, &episode, 300.0, false)
        .await;

    // It starts at her Progress, so its first tick writes 30 seconds further on.
    setup.start(&setup.alices, &episode, Some(length)).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (330.0, false))
        .await;

    // 300 seconds after the start, Kitchen reaches the end of the episode.
    setup.advance_and_settle(265).await;
    setup.read_every_second(5).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (length, true))
        .await;
    setup.wait_until_no_handoff().await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "STOPPED");
}

#[tokio::test]
async fn a_group_stopped_short_of_the_end_is_not_finished() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    setup.advance(575).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (575.0, false))
        .await;

    // Stopped from the Sonos app 25 seconds before the end; the Bridge next reads Kitchen
    // after the time it would have reached the end.
    setup.household.stop(&setup.kitchen);
    setup.advance_and_settle(30).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((575.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn a_group_stopped_five_seconds_before_the_end_is_not_finished() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    setup.advance(595).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (595.0, false))
        .await;

    // Stopped from the Sonos app 5 seconds before the end, where the Bridge reads Kitchen
    // every second: found stopped a second later, it was not played to the end.
    setup.household.stop(&setup.kitchen);
    setup.advance_and_settle(1).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((595.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);

    // Past the end, the next tick finds it stopped all the same.
    setup.advance_and_settle(30).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((595.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn a_group_stopped_three_seconds_before_the_end_is_not_finished() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    setup.advance(590).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (590.0, false))
        .await;

    // Read every second from 595; stopped from the Sonos app at 597, found stopped at 598.
    setup.advance_and_read(5).await;
    setup.read_every_second(2).await;
    setup.household.stop(&setup.kitchen);
    setup.advance_and_settle(1).await;
    setup.advance_and_settle(30).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn a_group_stopped_after_failed_reads_near_the_end_is_not_finished() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    setup.advance(590).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (590.0, false))
        .await;

    // Read playing at 595 and 596; Kitchen fails to tell what it plays at 597 and 598, and is
    // stopped from the Sonos app at 598; found stopped at 599. Of the 3 seconds since it was
    // last seen playing, at most 2 count as played: 596 + 2, plus a second of position
    // granularity, falls short of the end at 600.
    setup.advance_and_read(5).await;
    setup.read_every_second(1).await;
    setup
        .household
        .set_fault(&setup.kitchen, Fault::FailTransportInfo);
    setup.read_every_second(2).await;
    setup.household.stop(&setup.kitchen);
    setup.household.set_fault(&setup.kitchen, Fault::None);
    setup.advance_and_settle(1).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);

    // Past the end, the next tick finds it stopped all the same.
    setup.advance_and_settle(30).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn a_group_played_to_its_end_after_failed_reads_near_it_is_finished_at_once() {
    let setup = setup().await;
    let episode = setup.episode(0);
    let length = EPISODE_DURATIONS[0];
    // Started 310 seconds in, Kitchen reaches the end 290 seconds later, between two ticks.
    setup
        .set_progress(&setup.alice, &episode, 310.0, false)
        .await;
    setup.start(&setup.alices, &episode, Some(length)).await;
    setup.advance(270).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (580.0, false))
        .await;

    // Read every second from 595 to 597; Kitchen fails to tell what it plays at 598 and 599,
    // then plays on to the end at 600 and stops there: Finished is written then, not at the
    // next tick.
    setup.advance_and_read(15).await;
    setup.read_every_second(2).await;
    setup
        .household
        .set_fault(&setup.kitchen, Fault::FailTransportInfo);
    setup.read_every_second(2).await;
    setup.household.set_fault(&setup.kitchen, Fault::None);
    setup.advance(1).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (length, true))
        .await;
    setup.wait_until_no_handoff().await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "STOPPED");
}

#[tokio::test]
async fn near_the_end_the_group_is_read_without_asking_whom_the_key_acts_for_until_finished_is_due()
{
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let length = EPISODE_DURATIONS[0];
    // Started 310 seconds in, Kitchen reaches the end 290 seconds later, between two ticks.
    setup
        .set_progress(&setup.alice, &episode, 310.0, false)
        .await;
    setup.start(&setup.alices, &episode, Some(length)).await;
    setup.advance(270).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (580.0, false))
        .await;
    let asked = proxy.identity_requests();

    // Read every second from 595 to 599 with no write due: the Library Server isn't asked
    // whom the key acts for, so the reads stay a second apart however slow it is.
    setup.advance_and_read(15).await;
    setup.read_every_second(4).await;
    assert_eq!(proxy.identity_requests(), asked);

    // Found stopped at its end at 600, the Finished write is due: asked once, for that write
    // (the key check that comes before each write), then nothing more is written.
    setup.advance(1).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (length, true))
        .await;
    assert_eq!(proxy.identity_requests(), asked + 1);
    setup.wait_until_no_handoff().await;
}

#[tokio::test]
async fn a_tick_among_the_reads_near_the_end_asks_nothing_so_a_slow_library_server_loses_no_end() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let length = EPISODE_DURATIONS[0];
    // Started 27 seconds in, Kitchen is 3 seconds from the end at the tick at 570.
    setup
        .set_progress(&setup.alice, &episode, 27.0, false)
        .await;
    setup.start(&setup.alices, &episode, Some(length)).await;
    setup.advance(568).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (595.0, false))
        .await;
    // The read near the end comes at 569.5, so the next one comes at 570.5, after the tick
    // at 570: reads and ticks off the same second, as on a real clock.
    let before = (setup.asked(READ), setup.asked(READ_POSITION));
    setup.clock.advance(Duration::from_millis(1500));
    setup.household.clock_followed().await;
    let read = async || setup.asked(READ) > before.0 && setup.asked(READ_POSITION) > before.1;
    eventually("the Bridge never read Kitchen at 569.5", WITHIN, read).await;
    setup.settle().await;

    // The Library Server takes 2.5 seconds to tell whom a key acts for. The tick at 570 is
    // one of the reads near the end: at 570.5 the Bridge doesn't ask first, it reads Kitchen,
    // so time moved on 3 seconds from there finds Kitchen stopped at its end, close enough to
    // that read to count as played to it.
    let before = (
        proxy.identity_requests(),
        setup.asked(READ),
        setup.asked(READ_POSITION),
    );
    proxy.delay_next_identity(Duration::from_millis(2500));
    setup.advance(1).await;
    let acted = async || {
        proxy.identity_requests() > before.0
            || (setup.asked(READ) > before.1 && setup.asked(READ_POSITION) > before.2)
    };
    eventually("the Bridge did nothing at the tick", WITHIN, acted).await;
    assert_eq!(proxy.identity_requests(), before.0, "asked at the tick");
    // The Finished write's own key check comes at full speed.
    proxy.delay_next_identity(Duration::ZERO);
    setup.advance(3).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (length, true))
        .await;
    setup.wait_until_no_handoff().await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "STOPPED");
}

#[tokio::test]
async fn an_outside_resume_first_seen_at_a_tick_near_the_end_keeps_the_end() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let length = EPISODE_DURATIONS[0];
    // Started 536 seconds in: the tick at 30 writes 566, then Bob pauses and the Sonos app
    // resumes Kitchen, which the Bridge doesn't see.
    setup
        .set_progress(&setup.alice, &episode, 536.0, false)
        .await;
    setup.start(&setup.alices, &episode, Some(length)).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (566.0, false))
        .await;
    setup.pause().await;
    let sonos_app = sonos::Upnp::start(setup.household.ssdp(), Arc::new(clock::SystemClock));
    sonos_app
        .resume(setup.kitchen.uuid())
        .await
        .expect("resume");
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");

    // The Library Server takes 2.5 seconds to tell whom a key acts for. The tick at 60 first
    // sees Kitchen playing, at 596, 4 seconds from the end: the reads near the end have begun,
    // so the visit right after it reads Kitchen without asking first, and writes nothing.
    let asked = proxy.identity_requests();
    let before = (setup.asked(READ), setup.asked(READ_POSITION));
    proxy.delay_next_identity(Duration::from_millis(2500));
    setup.advance(30).await;
    let both =
        async || setup.asked(READ) >= before.0 + 2 && setup.asked(READ_POSITION) >= before.1 + 2;
    eventually(
        "the tick and the visit after it never read Kitchen",
        WITHIN,
        both,
    )
    .await;
    assert_eq!(proxy.identity_requests(), asked, "asked near the end");
    // The Finished write's own key check comes at full speed.
    proxy.delay_next_identity(Duration::ZERO);
    setup.settle().await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((566.0, false))
    );

    // Read every second up to 599, then found stopped at its end.
    setup.read_every_second(3).await;
    setup.advance(1).await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "STOPPED");
    setup
        .wait_for_progress(&setup.alice, &episode, (length, true))
        .await;
    setup.wait_until_no_handoff().await;
}

#[tokio::test]
async fn the_ticks_write_again_once_the_group_plays_on_past_where_the_end_was_expected() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    // Audiobookshelf holds the episode as 600 seconds long; Kitchen plays it for 700.
    setup
        .set_progress(&setup.alice, &episode, 540.0, false)
        .await;
    setup.start(&setup.alices, &episode, Some(700.0)).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (570.0, false))
        .await;
    setup.settle().await;
    let writes = proxy.progress_writes();

    // Read every second from 595 to 606, the tick at 600 among them: nothing written.
    setup.advance_and_read(25).await;
    setup.read_every_second(11).await;
    setup.settle().await;
    assert_eq!(proxy.progress_writes(), writes);
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");

    // Seen playing more than 5 seconds past where the end was expected, the reads near the
    // end stop, and the tick at 90 writes again.
    setup.advance(24).await;
    let wrote = async || proxy.progress_writes() > writes;
    eventually("the tick at 90 never wrote", WITHIN, wrote).await;
    // Kitchen at 630, past the 600 seconds Audiobookshelf holds: Audiobookshelf 2.37.2 marks
    // the Item Finished itself for a position past its length (see the README), though the
    // Bridge's write leaves Finished unset.
    setup
        .wait_for_progress(&setup.alice, &episode, (630.0, true))
        .await;
}

#[tokio::test]
async fn a_tick_passing_while_a_near_end_visit_waits_for_the_turn_asks_nothing() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 26.0, false)
        .await;
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    // The catch-up visit for the tick at 30, at 567.9, writes 593; the reads near the end then
    // come at 569.9, 570.9, and so on.
    setup.clock.advance(Duration::from_millis(567_900));
    setup.household.clock_followed().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (593.0, false))
        .await;
    setup.settle().await;

    // Bob pauses with his write held, so he holds Kitchen's turn; the Sonos app resumes at
    // once. The read near the end at 569.9 waits for the turn while the tick at 570 passes,
    // and reads at 570.1 (Kitchen at 596.1), after the tick.
    let held = proxy.hold_next_progress_write();
    let writes = proxy.progress_writes();
    let api = setup.bridge.api();
    let pause = api.pause_group(&setup.bobs, setup.kitchen.uuid());
    let rest = async {
        let pause_write = async || proxy.progress_writes() > writes;
        eventually("the pause's write never came", WITHIN, pause_write).await;
        let sonos_app = sonos::Upnp::start(setup.household.ssdp(), Arc::new(clock::SystemClock));
        sonos_app
            .resume(setup.kitchen.uuid())
            .await
            .expect("resume");
        setup.clock.advance(Duration::from_millis(2000));
        setup.household.clock_followed().await;
        // Real time for the visit at 569.9 to begin and wait for the turn.
        tokio::time::sleep(Duration::from_millis(300)).await;
        setup.clock.advance(Duration::from_millis(200));
        setup.household.clock_followed().await;
        let reads = setup.asked(READ_POSITION);
        held.release().await;
        let read = async || setup.asked(READ_POSITION) > reads;
        eventually("the waiting visit never read Kitchen", WITHIN, read).await;
    };
    let (_, ()) = tokio::join!(pause, rest);
    setup.settle().await;

    // The Library Server takes 1.5 seconds to tell whom a key acts for. The next visit, at
    // 570.9 with the tick at 570 due, is among the reads near the end for Kitchen as last
    // seen (596.1 at 570.1, end expected at 574.1): it reads without asking first.
    let before = (
        proxy.identity_requests(),
        setup.asked(READ),
        setup.asked(READ_POSITION),
    );
    proxy.delay_next_identity(Duration::from_millis(1500));
    setup.clock.advance(Duration::from_millis(800));
    setup.household.clock_followed().await;
    let acted = async || {
        proxy.identity_requests() > before.0
            || (setup.asked(READ) > before.1 && setup.asked(READ_POSITION) > before.2)
    };
    eventually("the Bridge did nothing at 570.9", WITHIN, acted).await;
    assert_eq!(
        proxy.identity_requests(),
        before.0,
        "asked at a tick among the reads near the end"
    );
    proxy.delay_next_identity(Duration::ZERO);
}

#[tokio::test]
async fn a_start_replacing_a_handoff_paused_then_stopped_near_the_end_writes_no_finished() {
    let setup = setup().await;
    let first = setup.episode(0);
    alice_paused_then_stopped_a_second_before_the_end(&setup).await;

    setup.start(&setup.bobs, &setup.episode(1), None).await;
    assert_eq!(
        setup.progress(&setup.alice, &first).await,
        Some((599.0, false))
    );
    assert_bobs_handoff_listed(&setup).await;
}

#[tokio::test]
async fn a_group_paused_then_stopped_near_the_end_is_not_finished() {
    let setup = setup().await;
    let first = setup.episode(0);
    alice_paused_then_stopped_a_second_before_the_end(&setup).await;

    // Past the end, the next tick finds Kitchen stopped, last seen paused.
    setup.advance_and_settle(30).await;
    assert_eq!(
        setup.progress(&setup.alice, &first).await,
        Some((599.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn pausing_just_before_the_end_does_not_set_finished() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    setup.advance(595).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (595.0, false))
        .await;

    // Five seconds before the end.
    setup.pause().await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((595.0, false))
    );
    setup.advance_and_settle(60).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((595.0, false))
    );
    assert_eq!(
        setup.household.transport_state(&setup.kitchen),
        "PAUSED_PLAYBACK"
    );
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn a_group_paused_near_the_end_then_resumed_finishes_at_the_end() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let length = EPISODE_DURATIONS[0];
    setup.start(&setup.alices, &episode, Some(length)).await;
    setup.advance(595).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (595.0, false))
        .await;

    // Paused 5 seconds before the end for 30 seconds: nothing is written meanwhile.
    setup.pause().await;
    let writes = proxy.progress_writes();
    setup.advance_and_settle(30).await;
    assert_eq!(proxy.progress_writes(), writes);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((595.0, false))
    );

    // Resumed from the App, it plays on to the end of the episode.
    setup.resume().await;
    setup.read_every_second(5).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (length, true))
        .await;
    setup.wait_until_no_handoff().await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "STOPPED");
}

#[tokio::test]
async fn a_finished_write_that_fails_is_tried_again() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let length = EPISODE_DURATIONS[0];

    // The Library Server fails the Finished write: the Handoff stays for another try.
    setup.ended_with_finished_failing(&proxy, 1).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);

    // The next try lands.
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (length, true))
        .await;
    setup.wait_until_no_handoff().await;
}

#[tokio::test]
async fn a_finished_write_that_keeps_failing_ends_the_handoff_after_three_tries() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);

    setup.ended_with_finished_failing(&proxy, 4).await;
    for tries in 1..=2 {
        let failed = async || proxy.progress_writes_failed() == tries;
        eventually("a Finished write never came", WITHIN, failed).await;
        setup.settle().await;
        assert_eq!(setup.handoffs().await, 1);
        setup.advance(30).await;
    }
    setup.wait_until_no_handoff().await;
    assert_eq!(proxy.progress_writes_failed(), 3);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
}

#[tokio::test]
async fn a_group_resumed_from_the_app_after_a_failed_finished_write_plays_on_unfinished() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup.ended_with_finished_failing(&proxy, 1).await;

    // Bob resumes Kitchen, which plays the episode again from its start at 605 seconds: the
    // next tick writes where it is, not Finished, and the Handoff goes on.
    setup.resume().await;
    setup.advance_and_settle(25).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((25.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
}

#[tokio::test]
async fn a_group_playing_again_after_a_failed_finished_write_is_not_finished() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup.ended_with_finished_failing(&proxy, 1).await;

    // Played again from outside the App: the Bridge finds it playing at the next tick, writes
    // where it is, not Finished, and the Handoff goes on.
    setup
        .household
        .set_transport_state(&setup.kitchen, "PLAYING");
    setup.advance_and_settle(25).await;
    let progress = setup.progress(&setup.alice, &episode).await;
    assert!(
        matches!(progress, Some((position, false)) if position < 590.0),
        "{progress:?}"
    );
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn a_group_resumed_from_the_app_then_stopped_after_a_failed_finished_write_is_not_finished() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup.ended_with_finished_failing(&proxy, 1).await;

    // Bob resumes Kitchen, which plays the episode again from its start, and before the next
    // tick it is stopped from the Sonos app: stopped short of the end, so nothing is written
    // and the Handoff stays.
    setup.resume().await;
    setup.household.stop(&setup.kitchen);
    setup.advance_and_settle(25).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn a_key_rejected_on_a_finished_retry_is_revoked_ending_the_handoff() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup.ended_with_finished_failing(&proxy, 1).await;

    proxy.reject_progress_writes();
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    assert_eq!(
        setup.bridge.api().current_user_error(&setup.alices).await,
        SESSION_INVALID
    );
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
}

#[tokio::test]
async fn a_start_replacing_a_handoff_whose_finished_write_failed_writes_it() {
    let (proxy, setup) = setup_with_proxy().await;
    setup.ended_with_finished_failing(&proxy, 1).await;

    setup.start(&setup.bobs, &setup.episode(1), None).await;
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((EPISODE_DURATIONS[0], true))
    );
    assert_eq!(setup.progress(&setup.bob, &setup.episode(0)).await, None);
}

#[tokio::test]
async fn a_start_replacing_a_handoff_resumed_then_stopped_during_a_finished_retry_writes_no_finished()
 {
    let (proxy, setup) = setup_with_proxy().await;
    let (first, second) = (setup.episode(0), setup.episode(1));
    setup.ended_with_finished_failing(&proxy, 1).await;

    // The retry at the tick at 630 waits 2.5 seconds to learn whom the key acts for.
    // Meanwhile Bob resumes Kitchen from the App (the episode plays again from its start),
    // it is stopped from the Sonos app, and Bob starts his episode on it: Kitchen didn't play
    // to the end since it was resumed, so nothing is written for Alice.
    let asked = proxy.identity_requests();
    proxy.delay_next_identity(Duration::from_millis(2500));
    setup.advance(25).await;
    let retrying = async || proxy.identity_requests() > asked;
    eventually("the retry never asked", WITHIN, retrying).await;
    setup.resume().await;
    setup.household.stop(&setup.kitchen);
    setup.start(&setup.bobs, &second, None).await;
    assert_eq!(
        setup.progress(&setup.alice, &first).await,
        Some((590.0, false))
    );
    assert_bobs_handoff_listed(&setup).await;
}

#[tokio::test]
async fn a_group_resumed_paused_and_stopped_during_a_finished_retry_is_not_finished() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup.ended_with_finished_failing(&proxy, 1).await;

    // The retry at the tick at 630 waits 2.5 seconds to learn whom the key acts for.
    // Meanwhile Bob resumes Kitchen from the App (the episode plays again from its start) and
    // pauses it at once, writing 0, and it is stopped from the Sonos app: the retry then
    // finds Kitchen stopped, last seen paused, and writes nothing; the Handoff stays.
    let asked = proxy.identity_requests();
    proxy.delay_next_identity(Duration::from_millis(2500));
    setup.advance(25).await;
    let retrying = async || proxy.identity_requests() > asked;
    eventually("the retry never asked", WITHIN, retrying).await;
    setup.resume().await;
    setup.pause().await;
    setup.household.stop(&setup.kitchen);
    let reads = setup.asked(READ);
    let read = async || setup.asked(READ) > reads;
    eventually("the retry never read Kitchen", WITHIN, read).await;
    setup.settle().await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((0.0, false))
    );
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn a_group_that_cant_be_read_past_its_end_is_read_at_a_bounded_rate() {
    // No lease from before the Bridge starts, so no notification, renewal or fresh lease's
    // snapshot wakes it into an extra read: only its own schedule reads Kitchen.
    let setup = setup_without_subscriptions().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(590).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (590.0, false))
        .await;

    // Kitchen stops answering what it plays; the Bridge expected the end at 600 seconds, so
    // reads it every second from 595 until 630.
    setup
        .household
        .set_fault(&setup.kitchen, Fault::FailTransportInfo);
    let reads = setup.asked(READ);
    setup.advance(4).await;
    for _ in 595..=630 {
        setup.advance_and_read(1).await;
    }
    // Then only at the ticks: the next at 660.
    for _ in 631..660 {
        setup.advance(1).await;
    }
    setup.advance_and_settle(1).await;
    assert_eq!(setup.asked(READ), reads + 36 + 1);
}

#[tokio::test]
async fn a_key_rejected_on_a_cadence_write_is_revoked_ending_the_handoff() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;

    proxy.reject_progress_writes();
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    assert_eq!(
        setup.bridge.api().current_user_error(&setup.alices).await,
        SESSION_INVALID
    );
    assert_eq!(setup.progress(&setup.alice, &episode).await, None);

    // Nothing supervises Kitchen any more: no read, and no write once writes pass again.
    proxy.pass_progress_writes();
    setup.assert_kitchen_unsupervised().await;
    assert_eq!(setup.progress(&setup.alice, &episode).await, None);
}

#[tokio::test]
async fn replaying_a_finished_item_clears_finished_once_progress_is_written() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 600.0, true)
        .await;

    // Finished, it starts at 0; the first Progress written leaves it unfinished.
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;

    // Marked Finished again by her own player, a pause's Progress clears it too.
    setup
        .set_progress(&setup.alice, &episode, 600.0, true)
        .await;
    setup.advance(10).await;
    setup.pause().await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((40.0, false))
    );
}

#[tokio::test]
async fn replaying_a_finished_item_clears_finished_also_at_the_position_it_was_finished_at() {
    let setup = setup().await;
    let episode = setup.episode(0);
    // Marked Finished 30 seconds in: the first tick writes that same position.
    setup.set_progress(&setup.alice, &episode, 30.0, true).await;

    setup.start(&setup.alices, &episode, None).await;
    setup.advance_and_settle(30).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((30.0, false))
    );
}

#[tokio::test]
async fn pausing_a_replayed_finished_item_at_its_start_clears_finished() {
    let setup = setup().await;
    let episode = setup.episode(0);
    // Marked Finished without ever being played.
    setup.set_progress(&setup.alice, &episode, 0.0, true).await;

    setup.start(&setup.alices, &episode, None).await;
    setup.pause().await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((0.0, false))
    );
}

#[tokio::test]
async fn replacing_a_handoff_writes_its_final_progress_before_the_new_one_starts() {
    let setup = setup().await;
    let (first, second) = (setup.episode(0), setup.episode(1));
    setup.start(&setup.alices, &first, None).await;
    setup.advance(100).await;
    setup
        .wait_for_progress(&setup.alice, &first, (100.0, false))
        .await;
    setup.advance(10).await;

    // Bob starts another episode on Kitchen: Alice's Handoff is replaced at 110 seconds, the
    // Progress written for her, with her key; none for Bob.
    setup.start(&setup.bobs, &second, None).await;
    assert_eq!(
        setup.progress(&setup.alice, &first).await,
        Some((110.0, false))
    );
    assert_eq!(setup.progress(&setup.bob, &first).await, None);

    // From here on Bob's Handoff gets Progress at its ticks, Alice's none.
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.bob, &second, (30.0, false))
        .await;
    setup.settle().await;
    assert_eq!(
        setup.progress(&setup.alice, &first).await,
        Some((110.0, false))
    );
    assert_eq!(setup.progress(&setup.alice, &second).await, None);

    // Alice replaces Bob's on a Kitchen that refuses to play it: Bob's Progress was written
    // before Kitchen was told to, so it is there although the start failed.
    setup.advance(5).await;
    setup
        .household
        .set_fault(&setup.kitchen, Fault::RefusePlayback);
    let refused = setup
        .bridge
        .api()
        .start_handoff_error(&setup.alices, &first, setup.kitchen.uuid())
        .await;
    assert_eq!(refused, GROUP_FAILED);
    assert_eq!(
        setup.progress(&setup.bob, &second).await,
        Some((35.0, false))
    );

    // Neither Handoff is left, and nothing writes Bob's Progress any more.
    assert_eq!(setup.handoffs().await, 0);
    setup.assert_kitchen_unsupervised().await;
    assert_eq!(
        setup.progress(&setup.bob, &second).await,
        Some((35.0, false))
    );
}

/// Alice's Handoff of episode 0 (600 seconds) on Kitchen, started at `from` seconds, and
/// Kitchen read by the Bridge once time moved on by `played` seconds; time stands still from
/// there, so Kitchen isn't read again.
async fn alice_read_at(setup: &Setup, from: f64, played: u64) {
    let first = setup.episode(0);
    setup.set_progress(&setup.alice, &first, from, false).await;
    let reads = setup.asked(READ);
    setup
        .start(&setup.alices, &first, Some(EPISODE_DURATIONS[0]))
        .await;
    if played == 0 {
        let read = async || setup.asked(READ) > reads;
        eventually("the Bridge never read Kitchen", WITHIN, read).await;
    } else {
        setup.advance_and_read(played).await;
    }
    setup.settle().await;
}

/// Alice's Handoff of episode 0 (600 seconds) on Kitchen, read by the Bridge a second before
/// the end, then paused by Bob from the App (writing 599 seconds) and stopped from the Sonos
/// app before the Bridge reads it again; time stands still from there.
async fn alice_paused_then_stopped_a_second_before_the_end(setup: &Setup) {
    alice_read_at(setup, 599.0, 0).await;
    setup.pause().await;
    setup.household.stop(&setup.kitchen);
}

/// Bob starts episode 1 on Kitchen while `takeover` has Kitchen taken over, and wins Kitchen's
/// turn while the Takeover checks Alice's key, that check held. The Takeover gives the check
/// 3 seconds (real time), so Bob's Library Server lookups are answered before `takeover`
/// (his key check's and Item lookup's answers held by the proxy): once the Takeover's check is
/// held and `meanwhile` done, his start has only Kitchen left to ask before it takes the turn.
/// Returns the held check, once Bob's Handoff is listed, and what `meanwhile` gave.
async fn replace_during_the_takeover_check<T>(
    proxy: &LibraryProxy,
    setup: &Setup,
    takeover: impl FnOnce(),
    meanwhile: impl AsyncFnOnce() -> T,
) -> (HeldRequest, T) {
    let mut bobs = (
        proxy.hold_next_identity_answer(),
        proxy.hold_next_item_answer(),
    );
    let replacement = setup.episode(1);
    let start = setup.start(&setup.bobs, &replacement, None);
    let race = async {
        bobs.0.answered().await;
        bobs.1.answered().await;
        let identities = proxy.identity_requests();
        let identity = proxy.hold_next_identity();
        takeover();
        eventually(
            "the Takeover's identity check never arrived",
            WITHIN,
            async || proxy.identity_requests() > identities,
        )
        .await;
        let value = meanwhile().await;
        bobs.0.release();
        bobs.1.release();
        (identity, value)
    };
    let ((), held) = tokio::join!(start, race);
    assert_bobs_handoff_listed(setup).await;
    held
}

/// Asserts Bob's Handoff of episode 1 is the one listed.
async fn assert_bobs_handoff_listed(setup: &Setup) {
    let listed = setup.bridge.api().handoffs(&setup.bobs).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(
        (&listed[0].item, &listed[0].started_by.user_id),
        (&setup.episode(1), &setup.bob.id)
    );
}

#[tokio::test]
async fn a_start_replacing_a_handoff_stopped_a_second_before_the_end_writes_finished() {
    let setup = setup().await;
    let (first, length) = (setup.episode(0), EPISODE_DURATIONS[0]);
    // A second before the end, the Bridge reads Kitchen at once.
    alice_read_at(&setup, 599.0, 0).await;

    // Stopped from the Sonos app before the Bridge reads it again (telling 0, as at the end
    // of a URL), and Bob starts his episode on it: within a second of the end, it can't be
    // told from one played to its end (Sonos tells whole seconds), so it counts as that.
    setup.household.stop(&setup.kitchen);
    setup.start(&setup.bobs, &setup.episode(1), None).await;
    assert_eq!(
        setup.progress(&setup.alice, &first).await,
        Some((length, true))
    );
    assert_bobs_handoff_listed(&setup).await;
}

#[tokio::test]
async fn a_start_replacing_a_handoff_played_to_its_end_before_the_next_read_writes_finished() {
    let setup = setup().await;
    let (first, length) = (setup.episode(0), EPISODE_DURATIONS[0]);
    // Read every second from 595 to 598 seconds, playing.
    alice_read_at(&setup, 590.0, 5).await;
    setup.read_every_second(3).await;

    // Kitchen can't tell what it plays for the reads at 599 and 600, and stops at its end at
    // 600, 2 seconds after it was last read playing. The Bridge's next read waits for time
    // to move on, so Bob's start, once Kitchen tells again, is the first to find it stopped.
    setup
        .household
        .set_fault(&setup.kitchen, Fault::FailTransportInfo);
    setup.read_every_second(2).await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "STOPPED");
    setup.household.set_fault(&setup.kitchen, Fault::None);
    setup.start(&setup.bobs, &setup.episode(1), None).await;
    assert_eq!(
        setup.progress(&setup.alice, &first).await,
        Some((length, true))
    );
    assert_bobs_handoff_listed(&setup).await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
}

#[tokio::test]
async fn a_start_replacing_a_handoff_stopped_short_of_the_end_writes_no_finished() {
    let setup = setup().await;
    let first = setup.episode(0);
    // Read 5 seconds before the end, then stopped from the Sonos app.
    alice_read_at(&setup, 590.0, 5).await;

    setup.household.stop(&setup.kitchen);
    setup.start(&setup.bobs, &setup.episode(1), None).await;
    assert_eq!(
        setup.progress(&setup.alice, &first).await,
        Some((590.0, false))
    );
    assert_bobs_handoff_listed(&setup).await;
}

#[tokio::test]
async fn takeover_source_writes_only_old_stream_progress_and_revokes_its_url() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.pause().await;
    let stream = setup.household.offered(&setup.kitchen).pop().unwrap();
    let other_item = setup.episode(1);
    setup
        .bridge
        .api()
        .start_handoff(&setup.bobs, &other_item, setup.office.uuid())
        .await;
    setup.household.fetched(&setup.office).await;
    setup.advance(7).await;
    let other = FakeTrack::new("External radio", Duration::from_secs(3600));
    setup.household.play(&setup.kitchen, other.clone());
    eventually("Kitchen Handoff did not end", WITHIN, async || {
        setup
            .bridge
            .api()
            .handoffs(&setup.bobs)
            .await
            .iter()
            .all(|handoff| handoff.group != setup.kitchen.uuid())
    })
    .await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    assert_eq!(setup.progress(&setup.bob, &episode).await, None);
    assert_eq!(setup.progress(&setup.alice, &other_item).await, None);
    assert_eq!(setup.handoffs().await, 1);
    assert_eq!(
        reqwest::get(&stream).await.unwrap().status(),
        reqwest::StatusCode::NOT_FOUND
    );
    let upnp = sonos::Upnp::start(setup.household.ssdp(), Arc::new(clock::SystemClock));
    let external = upnp.playback(setup.kitchen.uuid()).await.unwrap();
    assert_eq!(external.uri.as_deref(), Some(other.uri.as_str()));
    assert_eq!(external.state, sonos::TransportState::Playing);
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.bob, &other_item, (37.0, false))
        .await;
    let group = setup
        .bridge
        .api()
        .groups(&setup.bobs)
        .await
        .into_iter()
        .find(|group| group.id == setup.kitchen.uuid())
        .unwrap();
    assert!(group.handoff.is_none());
}

#[tokio::test]
async fn takeover_start_baselines_membership_at_play_not_before_replaced_progress() {
    let (proxy, setup) = setup_with_proxy().await;
    let old = setup.episode(0);
    let new = setup.episode(1);
    setup.start(&setup.alices, &old, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &old, (30.0, false))
        .await;
    setup.household.drop_notifications(true);
    let held = proxy.hold_next_progress_write();
    let writes = proxy.progress_writes();
    let api = setup.bridge.api();
    let start = api.start_handoff(&setup.alices, &new, setup.kitchen.uuid());
    let regroup = async {
        eventually("replacement never wrote old Progress", WITHIN, async || {
            proxy.progress_writes() > writes
        })
        .await;
        // Validation has already captured the old topology, but play has not resolved it.
        setup.household.join(&setup.office, &setup.kitchen);
        let initial = setup
            .household
            .hold_next_call(&setup.kitchen, "GetPositionInfo");
        held.release().await;
        initial
    };
    let (_, mut initial) = tokio::join!(start, regroup);
    initial.arrived().await;
    initial.release();
    setup.settle().await;
    assert_eq!(
        setup.handoffs().await,
        1,
        "initial reconciliation ended own start"
    );
    let stream = setup.household.uri(&setup.kitchen).unwrap();
    assert!(reqwest::get(&stream).await.unwrap().status().is_success());
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &new, (30.0, false))
        .await;
    assert_eq!(setup.handoffs().await, 1, "cadence ended own start");
    assert_eq!(
        setup.progress(&setup.alice, &old).await,
        Some((30.0, false))
    );
    assert!(reqwest::get(&stream).await.unwrap().status().is_success());
}

#[tokio::test]
async fn takeover_initial_reconcile_detects_regroup_after_play_before_start_finishes() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 60.0, false)
        .await;
    setup.household.drop_notifications(true);
    let mut seek = setup.household.hold_next_call(&setup.kitchen, "Seek");
    let api = setup.bridge.api();
    let start = api.start_handoff(&setup.alices, &episode, setup.kitchen.uuid());
    let regroup = async {
        seek.arrived().await;
        // Play succeeded with the old membership. No callback or clock tick can expose this
        // change: only the new supervisor's initial reconciliation can end it immediately.
        assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
        setup.household.join(&setup.office, &setup.kitchen);
        seek.release();
    };
    let (_, ()) = tokio::join!(start, regroup);
    let stream = setup.household.fetched(&setup.kitchen).await.uri;
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (60.0, false))
        .await;
    assert_eq!(
        reqwest::get(&stream).await.unwrap().status(),
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn takeover_event_taking_a_cadence_does_not_write_again_on_the_deferred_wake() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 580.0, false)
        .await;
    setup.start(&setup.alices, &episode, None).await;
    setup.advance_and_settle(25).await;
    let mut late = setup
        .household
        .hold_next_call(&setup.kitchen, "GetPositionInfo");
    // A late near-end read discovers the length was too short and stops end polling, but
    // spaces the next scheduled wake to 30.5, later than the cadence tick at 30.
    setup.clock.advance(Duration::from_millis(4500));
    late.arrived().await;
    late.release();
    setup.household.clock_followed().await;
    setup.settle().await;
    setup.household.drop_notifications(true);
    let mut first = setup
        .household
        .hold_next_call(&setup.kitchen, "GetPositionInfo");
    setup.clock.advance(Duration::from_millis(500));
    setup.household.clock_followed().await;
    setup.hint(0).await;
    first.arrived().await;
    first.release();
    setup
        // Audiobookshelf itself marks Progress past the Item's known length Finished.
        .wait_for_progress(&setup.alice, &episode, (610.0, true))
        .await;
    setup.settle().await;
    let writes = proxy.progress_writes();
    let mut deferred = setup
        .household
        .hold_next_call(&setup.kitchen, "GetPositionInfo");
    setup.clock.advance(Duration::from_millis(500));
    setup.household.clock_followed().await;
    setup.hint(1).await;
    deferred.arrived().await;
    deferred.release();
    setup.settle().await;
    assert_eq!(proxy.progress_writes(), writes, "cadence was taken twice");
}

#[tokio::test]
async fn takeover_membership_change_ends_only_the_affected_group() {
    let setup = setup().await;
    let third = setup.household.add_player("Bedroom");
    setup.start(&setup.alices, &setup.episode(0), None).await;
    setup
        .bridge
        .api()
        .start_handoff(&setup.bobs, &setup.episode(1), setup.office.uuid())
        .await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), (30.0, false))
        .await;
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (30.0, false))
        .await;
    // The final read must beat the cached/persisted cadence position.
    setup.advance(7).await;
    setup.household.join(&third, &setup.kitchen);
    eventually(
        "affected Handoffs stayed active after regrouping",
        WITHIN,
        async || {
            let handoffs = setup.bridge.api().handoffs(&setup.bobs).await;
            handoffs.len() == 1 && handoffs[0].group == setup.office.uuid()
        },
    )
    .await;
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), (37.0, false))
        .await;
    assert_eq!(
        setup.progress(&setup.bob, &setup.episode(1)).await,
        Some((30.0, false))
    );
    setup.advance(23).await;
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (60.0, false))
        .await;
}

#[tokio::test]
async fn takeover_coordinator_disappearance_ends_both_affected_handoffs() {
    let setup = setup().await;
    setup.start(&setup.alices, &setup.episode(0), None).await;
    setup
        .bridge
        .api()
        .start_handoff(&setup.bobs, &setup.episode(1), setup.office.uuid())
        .await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), (30.0, false))
        .await;
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (30.0, false))
        .await;
    setup
        .set_progress(&setup.alice, &setup.episode(0), 11.0, false)
        .await;
    setup
        .set_progress(&setup.bob, &setup.episode(1), 12.0, false)
        .await;
    setup.advance(7).await;
    setup.household.join(&setup.kitchen, &setup.office);
    setup.wait_until_no_handoff().await;
    // Either final write may land after the Bridge stopped waiting for it.
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), (30.0, false))
        .await;
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (37.0, false))
        .await;
}

#[tokio::test]
async fn takeover_after_pause_keeps_the_recovered_post_pause_position() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    let old_stream = setup.household.fetched(&setup.kitchen).await.uri;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.advance(7).await;
    setup.household.set_fault(&setup.kitchen, Fault::NoPosition);
    let mut gate = setup.household.hold_next_call(&setup.kitchen, "Pause");
    let pause = async {
        let playback = setup
            .bridge
            .api()
            .pause_group(&setup.bobs, setup.kitchen.uuid())
            .await;
        assert_eq!(playback.position, Some(37.0));
    };
    let recover = async {
        gate.arrived().await;
        setup.household.set_fault(&setup.kitchen, Fault::None);
        gate.release();
    };
    tokio::join!(pause, recover);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((37.0, false))
    );
    // A Takeover that wrote nothing would leave this sentinel.
    setup.settle().await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (37.0, false))
        .await;
    assert_eq!(
        reqwest::get(&old_stream).await.unwrap().status(),
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn takeover_after_pause_without_a_reliable_position_keeps_the_cached_position() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    let old_stream = setup.household.fetched(&setup.kitchen).await.uri;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.settle().await;
    setup.household.drop_notifications(true);
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.advance(7).await;
    // The pre-pause read tells 37 on the old stream, but while transitioning: not reliable.
    setup
        .household
        .set_transport_state(&setup.kitchen, "TRANSITIONING");
    assert_eq!(
        setup.household.position(&setup.kitchen),
        Duration::from_secs(37)
    );
    let mut gate = setup.household.hold_next_call(&setup.kitchen, "Pause");
    let pause = async {
        let playback = setup
            .bridge
            .api()
            .pause_group(&setup.bobs, setup.kitchen.uuid())
            .await;
        assert_eq!(playback.position, Some(37.0));
    };
    let fail_after_pause = async {
        gate.arrived().await;
        setup
            .household
            .set_transport_state(&setup.kitchen, "PLAYING");
        setup
            .household
            .set_fault(&setup.kitchen, Fault::FailTransportInfo);
        gate.release();
    };
    tokio::join!(pause, fail_after_pause);
    assert_eq!(
        setup.household.transport_state(&setup.kitchen),
        "PAUSED_PLAYBACK"
    );
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((11.0, false))
    );
    setup.household.set_fault(&setup.kitchen, Fault::None);
    setup.household.drop_notifications(false);
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    assert_eq!(
        reqwest::get(&old_stream).await.unwrap().status(),
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn takeover_immediately_after_skip_keeps_the_seek_target() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    let old_stream = setup.household.fetched(&setup.kitchen).await.uri;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.settle().await;
    setup.household.drop_notifications(true);
    let playback = setup
        .bridge
        .api()
        .skip_group(&setup.bobs, setup.kitchen.uuid(), Skip::Forward30)
        .await;
    assert_eq!(playback.position, Some(60.0));
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((60.0, false))
    );
    // A Takeover that wrote nothing would leave this sentinel.
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(false);
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (60.0, false))
        .await;
    assert_eq!(
        reqwest::get(&old_stream).await.unwrap().status(),
        reqwest::StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn takeover_pending_identity_replacement_preserves_unfinished_progress() {
    replacement_during_takeover(false).await;
}

#[tokio::test]
async fn takeover_pending_identity_replacement_preserves_pending_finished() {
    replacement_during_takeover(true).await;
}

async fn replacement_during_takeover(finished: bool) {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let expected = if finished {
        setup.ended_with_finished_failing(&proxy, 1).await;
        (EPISODE_DURATIONS[0], true)
    } else {
        setup.start(&setup.alices, &episode, None).await;
        setup.advance(30).await;
        setup
            .wait_for_progress(&setup.alice, &episode, (30.0, false))
            .await;
        setup.settle().await;
        (30.0, false)
    };
    let old_stream = setup.household.fetched(&setup.kitchen).await.uri;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    let radio = || {
        let radio = FakeTrack::new("Radio", Duration::from_secs(3600));
        setup.household.play(&setup.kitchen, radio);
    };
    let (identity, ()) =
        replace_during_the_takeover_check(&proxy, &setup, radio, async || {}).await;
    let replacement = setup.episode(1);
    // The replacement won the turn while the Takeover's identity check was still held.
    drop(identity);
    assert_eq!(setup.progress(&setup.alice, &episode).await, Some(expected));
    assert_eq!(setup.progress(&setup.bob, &episode).await, None);
    assert_eq!(
        reqwest::get(&old_stream).await.unwrap().status(),
        reqwest::StatusCode::NOT_FOUND
    );
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.bob, &replacement, (30.0, false))
        .await;
    assert_eq!(setup.progress(&setup.alice, &episode).await, Some(expected));
}

#[tokio::test]
async fn takeover_after_renewal_preserves_own_controls_and_replacement() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    let original = setup.bridge.api().handoffs(&setup.bobs).await;
    for action in 0..4 {
        match action {
            0 => setup.pause().await,
            1 => setup.resume().await,
            2 => {
                setup
                    .bridge
                    .api()
                    .skip_group(&setup.bobs, setup.kitchen.uuid(), Skip::Forward30)
                    .await;
            }
            _ => {
                setup
                    .bridge
                    .api()
                    .set_group_volume(&setup.bobs, setup.kitchen.uuid(), 45)
                    .await;
            }
        }
        setup.household.notify();
        // A cadence visit is a meaningful current-state reconciliation even if URI snapshots
        // are deduplicated. Volume has no RenderingControl subscription.
        setup.advance_and_settle(30).await;
        assert_eq!(setup.bridge.api().handoffs(&setup.bobs).await, original);
        let expected = match action {
            0 => 0.0,
            1 => 30.0,
            2 => 90.0,
            _ => 120.0,
        };
        setup
            .wait_for_progress(&setup.alice, &episode, (expected, false))
            .await;
    }
    assert!(setup.household.renewals() >= 12);
    setup.start(&setup.bobs, &setup.episode(1), None).await;
    let replacement = setup.bridge.api().handoffs(&setup.bobs).await;
    setup.household.notify();
    setup.advance_and_settle(30).await;
    assert_eq!(setup.bridge.api().handoffs(&setup.bobs).await, replacement);
    // At 150 seconds the original 60-second leases have expired. This end needs delivery
    // through a renewed lease: the next cadence remains 30 seconds away.
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("External", Duration::from_secs(3600)),
    );
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (120.0, false))
        .await;
    assert_eq!(
        setup.progress(&setup.bob, &setup.episode(1)).await,
        Some((30.0, false))
    );
}

#[tokio::test]
async fn takeover_subscription_failure_recovers_and_never_counts_as_a_source_change() {
    let mut setup = setup().await;
    setup.start(&setup.alices, &setup.episode(0), None).await;
    eventually("no transport lease", WITHIN, async || {
        setup
            .household
            .transport_subscription(&setup.kitchen)
            .is_some()
    })
    .await;
    let (sid, seq) = setup
        .household
        .transport_subscription(&setup.kitchen)
        .unwrap();
    // Only Kitchen's AVTransport lease `sid` has its renewal refused, with 503.
    setup.household.reject_renewals_of(&sid, true);
    setup.advance(31).await;
    eventually(
        "Kitchen's transport renewal was never refused",
        WITHIN,
        async || setup.household.rejected_renewals_of(&sid) > 0,
    )
    .await;
    // The Bridge took the 503 (and timed its retry) before time moves on.
    setup.bridge.wait_for_event(|event| {
        event["message"] == "Sonos subscription failed; retrying"
            && event["status"] == 503
            && event["service"] == "/MediaRenderer/AVTransport/Event"
            && event["lease"] == "retained"
    });
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), (31.0, false))
        .await;
    assert_eq!(setup.handoffs().await, 1);
    // Kitchen's last notification again: 200 while the Bridge holds a live lease for `sid`
    // (a duplicate, which changes nothing), 412 otherwise.
    let repeat_last = async |seq: u32| {
        reqwest::Client::new()
            .request(reqwest::Method::from_bytes(b"NOTIFY").unwrap(), format!("{}/sonos/events", setup.bridge.url()))
            .header("NT", "upnp:event").header("NTS", "upnp:propchange")
            .header("SID", &sid).header("SEQ", seq.wrapping_sub(1).to_string())
            .body(r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><ZoneGroupState>hint</ZoneGroupState></e:property></e:propertyset>"#)
            .send().await.unwrap().status()
    };
    // A refused renewal (503, not invalid SID) must not revoke the unexpired callback lease.
    assert_eq!(repeat_last(seq).await, reqwest::StatusCode::OK);
    setup.household.reject_renewals_of(&sid, false);
    let renewals = setup.household.renewals_of(&sid);
    setup.advance(6).await;
    // Kitchen's own lease, not any lease: another endpoint's retry can land first, and the
    // clock must not pass the original grant while Kitchen's retry is still on its way.
    eventually(
        "the refused renewal was never retried",
        WITHIN,
        async || setup.household.renewals_of(&sid) > renewals,
    )
    .await;
    // Past the original 60-second grant, after the cadence at 60: only a callback through
    // the renewed lease, still the original SID, can end the Handoff before the next one.
    setup.advance(24).await;
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), (61.0, false))
        .await;
    assert_eq!(
        setup
            .household
            .transport_subscription(&setup.kitchen)
            .map(|(renewed, _)| renewed),
        Some(sid.clone())
    );
    // The publisher renewing it does not mean the Bridge has taken its answer yet.
    eventually(
        "the Bridge never took the renewed lease",
        WITHIN,
        async || {
            let (_, seq) = setup
                .household
                .transport_subscription(&setup.kitchen)
                .unwrap();
            repeat_last(seq).await == reqwest::StatusCode::OK
        },
    )
    .await;
    // Only the recovered SID's own callback tells of the source change: the household
    // publishes nothing itself.
    setup.household.drop_notifications(true);
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("External", Duration::from_secs(3600)),
    );
    let (_, seq) = setup
        .household
        .transport_subscription(&setup.kitchen)
        .unwrap();
    let change = r#"&lt;Event xmlns="urn:schemas-upnp-org:metadata-1-0/AVT/"&gt;&lt;InstanceID val="0"&gt;&lt;AVTransportURI val="http://external/radio.mp3"/&gt;&lt;/InstanceID&gt;&lt;/Event&gt;"#;
    let response = reqwest::Client::new()
        .request(reqwest::Method::from_bytes(b"NOTIFY").unwrap(), format!("{}/sonos/events", setup.bridge.url()))
        .header("NT", "upnp:event").header("NTS", "upnp:propchange")
        .header("SID", &sid).header("SEQ", seq.to_string())
        .body(format!(r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><LastChange>{change}</LastChange></e:property></e:propertyset>"#))
        .send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), (61.0, false))
        .await;
}

#[tokio::test]
async fn takeover_during_a_bridge_pause_is_not_suppressed() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    let before = proxy.progress_writes();
    let held = proxy.hold_next_progress_write();
    let pause = setup.pause();
    let external = async {
        eventually("pause write never arrived", WITHIN, async || {
            proxy.progress_writes() > before
        })
        .await;
        setup.household.play(
            &setup.kitchen,
            FakeTrack::new("External", Duration::from_secs(3600)),
        );
        held.release().await;
    };
    tokio::join!(pause, external);
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

#[tokio::test]
async fn takeover_writes_progress_before_ending_and_ends_even_if_the_write_fails() {
    for fail in [false, true] {
        let (proxy, setup) = setup_with_proxy().await;
        let episode = setup.episode(0);
        setup.start(&setup.alices, &episode, None).await;
        setup.advance(30).await;
        setup
            .wait_for_progress(&setup.alice, &episode, (30.0, false))
            .await;
        if fail {
            proxy.fail_progress_writes(1);
        }
        let before = proxy.progress_writes();
        let held = (!fail).then(|| proxy.hold_next_progress_write());
        setup.household.play(
            &setup.kitchen,
            FakeTrack::new("External", Duration::from_secs(3600)),
        );
        eventually("final Progress write never arrived", WITHIN, async || {
            proxy.progress_writes() > before
        })
        .await;
        if let Some(held) = held {
            assert_eq!(
                setup.handoffs().await,
                1,
                "Handoff ended before its final write completed"
            );
            held.release().await;
        }
        setup.wait_until_no_handoff().await;
        setup
            .wait_for_progress(&setup.alice, &episode, (30.0, false))
            .await;
        assert_eq!(proxy.progress_writes_failed(), usize::from(fail));
    }
}

#[tokio::test]
async fn takeover_failed_state_read_retries_without_ending_on_the_failure() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup
        .household
        .set_fault(&setup.kitchen, Fault::FailTransportInfo);
    let reads = setup.asked(READ);
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("External", Duration::from_secs(3600)),
    );
    eventually("event was never reconciled", WITHIN, async || {
        setup.asked(READ) > reads
    })
    .await;
    setup.settle().await;
    assert_eq!(setup.handoffs().await, 1);
    setup.household.set_fault(&setup.kitchen, Fault::None);
    // Retry shares the next normal cadence; the failure itself preserved the Handoff.
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

#[tokio::test]
async fn takeover_final_progress_never_follows_a_key_moved_to_another_user() {
    let setup = setup().await;
    let episode = setup.episode(0);
    let alice_reader = AbsUser {
        id: setup.alice.id.clone(),
        username: setup.alice.username.clone(),
        api_key: setup.abs.new_api_key(&setup.alice.id).await,
    };
    setup.set_progress(&setup.bob, &episode, 77.0, false).await;
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup
        .abs
        .move_api_key(&setup.alice.api_key, &setup.bob.id)
        .await;
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("External", Duration::from_secs(3600)),
    );
    setup.wait_until_no_handoff().await;
    assert_eq!(
        setup.progress(&alice_reader, &episode).await,
        Some((30.0, false))
    );
    assert_eq!(
        setup.progress(&setup.bob, &episode).await,
        Some((77.0, false))
    );
    assert_eq!(
        setup.bridge.api().home_error(&setup.alices).await,
        SESSION_INVALID
    );
}

#[tokio::test]
async fn takeover_of_a_stopped_stream_retains_its_last_reliable_position() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.household.stop(&setup.kitchen);
    setup.advance_and_settle(30).await;
    assert_eq!(setup.handoffs().await, 1);
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.join(&setup.office, &setup.kitchen);
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

#[tokio::test]
async fn takeover_topology_read_failure_keeps_the_handoff_and_recovers() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    let reads = setup
        .household
        .asked(&setup.kitchen, "ZoneGroupTopology#GetZoneGroupState");
    setup.household.set_fault(&setup.kitchen, Fault::Garbage);
    setup.household.set_fault(&setup.office, Fault::Garbage);
    setup.household.join(&setup.office, &setup.kitchen);
    eventually("no topology reconciliation", WITHIN, async || {
        setup
            .household
            .asked(&setup.kitchen, "ZoneGroupTopology#GetZoneGroupState")
            > reads
    })
    .await;
    // Complete a turn-taking request while topology still fails; the failure is expected.
    let authorization = format!("Bearer {}", setup.bobs.token.expose());
    let response = setup
        .bridge
        .api()
        .post(
            "/api/groups/volume",
            Some(&authorization),
            serde_json::json!({"group": setup.kitchen.uuid(), "volume": 20}),
        )
        .await;
    assert_eq!(response.status(), reqwest::StatusCode::BAD_GATEWAY);
    assert_eq!(setup.handoffs().await, 1);
    setup.household.set_fault(&setup.kitchen, Fault::None);
    setup.household.set_fault(&setup.office, Fault::None);
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (60.0, false))
        .await;
}

#[tokio::test]
async fn takeover_slow_valid_identity_keeps_the_final_write_and_does_not_hold_controls() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    let before = proxy.identity_requests();
    proxy.delay_next_identity(Duration::from_millis(1400));
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("External", Duration::from_secs(3600)),
    );
    eventually("Takeover never checked identity", WITHIN, async || {
        proxy.identity_requests() > before
    })
    .await;
    let began = Instant::now();
    setup
        .bridge
        .api()
        .set_group_volume(&setup.bobs, setup.kitchen.uuid(), 42)
        .await;
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "identity check held the Group turn"
    );
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

#[tokio::test]
async fn takeover_cadence_detects_a_lost_notification_even_while_transitioning() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.household.drop_notifications(true);
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("External", Duration::from_secs(3600)),
    );
    setup
        .household
        .set_transport_state(&setup.kitchen, "TRANSITIONING");
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

#[tokio::test]
async fn takeover_cadence_detects_membership_and_coordinator_changes_without_notifications() {
    for coordinator in [false, true] {
        let setup = setup().await;
        let episode = setup.episode(0);
        setup.start(&setup.alices, &episode, None).await;
        setup.advance(30).await;
        setup
            .wait_for_progress(&setup.alice, &episode, (30.0, false))
            .await;
        assert_eq!(setup.handoffs().await, 1);
        setup
            .set_progress(&setup.alice, &episode, 11.0, false)
            .await;
        setup.household.drop_notifications(true);
        if coordinator {
            setup.household.join(&setup.kitchen, &setup.office);
        } else {
            setup.household.join(&setup.office, &setup.kitchen);
        }
        setup.advance(30).await;
        setup.wait_until_no_handoff().await;
        let expected = if coordinator { 30.0 } else { 60.0 };
        setup
            .wait_for_progress(&setup.alice, &episode, (expected, false))
            .await;
    }
}

#[tokio::test]
async fn takeover_preserves_a_due_finished_update_after_a_failed_write() {
    let (proxy, setup) = setup_with_proxy().await;
    setup.ended_with_finished_failing(&proxy, 1).await;
    let mut cleared = FakeTrack::new("Cleared queue", Duration::from_secs(3600));
    cleared.uri.clear();
    setup.household.play(&setup.kitchen, cleared);
    setup.advance_and_settle(30).await;
    assert_eq!(
        setup.handoffs().await,
        1,
        "empty URI is not Takeover evidence"
    );
    assert_ne!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((EPISODE_DURATIONS[0], true))
    );
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("External", Duration::from_secs(3600)),
    );
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(
            &setup.alice,
            &setup.episode(0),
            (EPISODE_DURATIONS[0], true),
        )
        .await;
}

/// Alice's Finished write at the end of the Item failed and is still due; the old stream is
/// played again outside the App, to 5 seconds, unseen by supervision. A regroup then ends the
/// Handoff with that 5, not Finished: replay on the exact stream drops the pending Finished, as
/// an ordinary visit would.
#[tokio::test]
async fn takeover_after_the_old_stream_plays_again_drops_a_pending_finished() {
    let (proxy, setup) = setup_with_proxy().await;
    let old = played_again_with_finished_pending(&proxy, &setup).await;
    setup.household.join(&setup.office, &setup.kitchen);
    setup.hint(1).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old).await;
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((5.0, false))
    );
}

/// As before, but Bob's start wins Kitchen's turn while Takeover checks Alice's key: the
/// replacement drops the pending Finished alike, writes 5, and Bob's stream plays.
#[tokio::test]
async fn a_replacement_after_the_old_stream_plays_again_drops_a_pending_finished() {
    let (proxy, setup) = setup_with_proxy().await;
    let old = played_again_with_finished_pending(&proxy, &setup).await;
    let regroup = || {
        setup.household.drop_notifications(false);
        setup.household.join(&setup.office, &setup.kitchen);
    };
    let (identity, ()) =
        replace_during_the_takeover_check(&proxy, &setup, regroup, async || {}).await;
    drop(identity);
    assert_gone(&old).await;
    let new = setup.household.uri(&setup.kitchen).unwrap();
    assert_ne!(new, old);
    assert!(serves(&new).await);
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((5.0, false))
    );
}

/// As above, but Kitchen is then paused outside the App, unseen too: paused on the exact
/// stream is played again, so the regroup still ends the Handoff with 5, not Finished.
#[tokio::test]
async fn takeover_after_the_old_stream_paused_again_drops_a_pending_finished() {
    let (proxy, setup) = setup_with_proxy().await;
    let old = played_again_with_finished_pending(&proxy, &setup).await;
    setup.household.pause(&setup.kitchen);
    assert_eq!(
        setup.household.transport_state(&setup.kitchen),
        "PAUSED_PLAYBACK"
    );
    setup.household.join(&setup.office, &setup.kitchen);
    setup.hint(1).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old).await;
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((5.0, false))
    );
}

/// As above, but Bob pauses the replay at 5 from the App, then Kitchen switches to Radio: the
/// Pause's own read of the exact stream playing drops the pending Finished, so Takeover ends
/// the Handoff with 5.
#[tokio::test]
async fn takeover_after_a_pause_of_the_replayed_stream_drops_a_pending_finished() {
    let (proxy, setup) = setup_with_proxy().await;
    let old = played_again_with_finished_pending(&proxy, &setup).await;
    setup.pause().await;
    assert_eq!(setup.household.position(&setup.kitchen).as_secs(), 5);
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old).await;
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((5.0, false))
    );
}

/// As above, but Bob's forward skip reads the replay at 5 and Kitchen switches to Radio while
/// its Seek is on its way: the skip is refused and writes nothing, yet its read of the exact
/// stream playing drops the pending Finished, so Takeover ends the Handoff with 5.
#[tokio::test]
async fn takeover_after_a_refused_skip_of_the_replayed_stream_drops_a_pending_finished() {
    let (proxy, setup) = setup_with_proxy().await;
    let old = played_again_with_finished_pending(&proxy, &setup).await;
    let writes = proxy.progress_writes();
    let mut held = setup.household.hold_next_call(&setup.kitchen, "Seek");
    let api = setup.bridge.api();
    let skip = api.control_error(
        &setup.bobs,
        setup.kitchen.uuid(),
        GroupControl::Skip(Skip::Forward30),
    );
    let switch = async {
        held.arrived().await;
        setup.household.play(
            &setup.kitchen,
            FakeTrack::new("Radio", Duration::from_secs(3600)),
        );
        held.release();
    };
    let (refused, ()) = tokio::join!(skip, switch);
    assert_eq!(refused, NO_HANDOFF);
    assert_eq!(proxy.progress_writes(), writes, "the skip wrote Progress");
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old).await;
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((5.0, false))
    );
}

/// Alice's Finished write is still due with Kitchen stopped at the end; Bob skips back from
/// the App, which leaves Kitchen stopped: not played again, so Takeover still writes Finished.
#[tokio::test]
async fn takeover_after_a_skip_on_the_stopped_group_keeps_a_pending_finished() {
    let (proxy, setup) = setup_with_proxy().await;
    eventually("leases never established", WITHIN, async || {
        setup.household.subscriptions().len() == 4
    })
    .await;
    setup.household.drop_notifications(true);
    setup.ended_with_finished_failing(&proxy, usize::MAX).await;
    let old = setup.household.uri(&setup.kitchen).unwrap();
    setup
        .bridge
        .api()
        .skip_group(&setup.bobs, setup.kitchen.uuid(), Skip::Back15)
        .await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "STOPPED");
    proxy.fail_progress_writes(0);
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old).await;
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((EPISODE_DURATIONS[0], true))
    );
}

/// Alice's Finished write is still due with Kitchen stopped at the end; Radio then plays on
/// Kitchen and Bob's refused Pause reads it: a foreign source playing is not the Handoff
/// played again, so Takeover still writes Finished.
#[tokio::test]
async fn takeover_after_a_control_read_a_foreign_source_keeps_a_pending_finished() {
    let (proxy, setup) = setup_with_proxy().await;
    eventually("leases never established", WITHIN, async || {
        setup.household.subscriptions().len() == 4
    })
    .await;
    setup.household.drop_notifications(true);
    setup.ended_with_finished_failing(&proxy, usize::MAX).await;
    let old = setup.household.uri(&setup.kitchen).unwrap();
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    let writes = proxy.progress_writes();
    // The refused Pause wakes Takeover at once; its key check (made before its Finished
    // write, never by the refused Pause) is held until writes are checked and enabled.
    let identities = proxy.identity_requests();
    let identity = proxy.hold_next_identity();
    let refused = setup
        .bridge
        .api()
        .control_error(&setup.bobs, setup.kitchen.uuid(), GroupControl::Pause)
        .await;
    assert_eq!(refused, NO_HANDOFF);
    assert_eq!(proxy.progress_writes(), writes, "the pause wrote Progress");
    proxy.fail_progress_writes(0);
    eventually(
        "the Takeover's identity check never arrived",
        WITHIN,
        async || proxy.identity_requests() > identities,
    )
    .await;
    identity.release().await;
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old).await;
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((EPISODE_DURATIONS[0], true))
    );
}

/// With notifications dropped: Alice's Handoff played to its end, its Finished write failed
/// and still due, then Kitchen resumed on the old stream outside the App and played to 5
/// seconds, unseen by supervision; the Library Server takes writes again. Returns the stream.
async fn played_again_with_finished_pending(proxy: &LibraryProxy, setup: &Setup) -> String {
    eventually("leases never established", WITHIN, async || {
        setup.household.subscriptions().len() == 4
    })
    .await;
    setup.household.drop_notifications(true);
    setup.ended_with_finished_failing(proxy, usize::MAX).await;
    let old = setup.household.uri(&setup.kitchen).unwrap();
    let player = sonos::Upnp::start(setup.household.ssdp(), Arc::new(clock::SystemClock));
    player.resume(setup.kitchen.uuid()).await.unwrap();
    setup.clock.advance(Duration::from_secs(5));
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
    assert_eq!(setup.household.position(&setup.kitchen).as_secs(), 5);
    assert_eq!(
        setup.household.uri(&setup.kitchen).as_deref(),
        Some(old.as_str())
    );
    assert_ne!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((EPISODE_DURATIONS[0], true))
    );
    proxy.fail_progress_writes(0);
    old
}

#[tokio::test]
async fn takeover_after_stopped_resume_retains_the_last_reliable_position() {
    let setup = setup().await;
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.household.stop(&setup.kitchen);
    setup.resume().await;
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("External", Duration::from_secs(3600)),
    );
    setup.wait_until_no_handoff().await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

#[tokio::test]
async fn takeover_callback_boundary_rejects_bad_input_and_preserves_replacement() {
    use reqwest::{Method, StatusCode};
    let setup = setup().await;
    setup.start(&setup.alices, &setup.episode(0), None).await;
    eventually("no GENA lease", WITHIN, async || {
        setup
            .household
            .transport_subscription(&setup.kitchen)
            .is_some()
    })
    .await;
    let (sid, seq) = setup
        .household
        .transport_subscription(&setup.kitchen)
        .unwrap();
    let old_uri = setup.household.uri(&setup.kitchen).unwrap();
    setup.start(&setup.bobs, &setup.episode(1), None).await;
    let replacement = setup.bridge.api().handoffs(&setup.bobs).await;
    let url = format!("{}/sonos/events", setup.bridge.url());
    let client = reqwest::Client::new();
    let body = format!(
        r#"<e:propertyset xmlns:e="urn:schemas-upnp-org:event-1-0"><e:property><LastChange>&lt;Event&gt;&lt;InstanceID val="0"&gt;&lt;CurrentTrackURI val="{old_uri}"/&gt;&lt;/InstanceID&gt;&lt;/Event&gt;</LastChange></e:property></e:propertyset>"#
    );
    let notify = |sid: &str, seq: &str, body: String| {
        client
            .request(Method::from_bytes(b"NOTIFY").unwrap(), &url)
            .header("NT", "upnp:event")
            .header("NTS", "upnp:propchange")
            .header("SID", sid)
            .header("SEQ", seq)
            .body(body)
    };
    assert_eq!(
        client.get(&url).send().await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    // The live lease's own SID, SEQ and a valid body: only the event subtype header is wrong.
    assert_eq!(
        client
            .request(Method::from_bytes(b"NOTIFY").unwrap(), &url)
            .header("NT", "upnp:event")
            .header("NTS", "upnp:propchanged")
            .header("SID", &sid)
            .header("SEQ", seq.to_string())
            .body(body.clone())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        notify(&sid, "invalid", body.clone())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        notify(&sid, &seq.to_string(), "<broken>".to_owned())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        notify(&sid, &seq.to_string(), "x".repeat(sonos::MAX_BODY + 1))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(
        notify("uuid:retired", "0", body.clone())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::PRECONDITION_FAILED
    );
    // A delayed pre-replacement value is only a hint. Current state is still the replacement.
    let forward = seq.wrapping_add(100);
    setup.settle().await;
    let reads = setup.asked(READ);
    for sequence in [forward, forward, forward - 1] {
        assert_eq!(
            notify(&sid, &sequence.to_string(), body.clone())
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    eventually(
        "delayed LastChange was not reconciled",
        WITHIN,
        async || setup.asked(READ) > reads,
    )
    .await;
    setup.settle().await;
    assert_eq!(setup.bridge.api().handoffs(&setup.bobs).await, replacement);
    setup.advance_and_settle(30).await;
    assert_eq!(setup.bridge.api().handoffs(&setup.bobs).await, replacement);
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (30.0, false))
        .await;
    setup.household.reject_subscriptions(true);
    setup.advance(61).await;
    eventually("expired SID still accepted", WITHIN, async || {
        notify(&sid, &forward.to_string(), body.clone())
            .send()
            .await
            .unwrap()
            .status()
            == StatusCode::PRECONDITION_FAILED
    })
    .await;
    assert_eq!(setup.bridge.api().handoffs(&setup.bobs).await, replacement);
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (91.0, false))
        .await;
}

/// Asserts that Bob's start, which replaced Alice's Handoff at 110 seconds after taking
/// `took`, went on although her Progress write didn't land: within the start's time, his
/// Handoff listed, her Progress as it was at 100 seconds, and nothing written with either
/// key in the other's Item.
async fn assert_replaced_without_progress(setup: &Setup, took: Duration) {
    let (first, second) = (setup.episode(0), setup.episode(1));
    assert!(took < START_TIME, "the start took {took:?}");
    assert_bobs_handoff_listed(setup).await;
    assert_eq!(
        setup.progress(&setup.alice, &first).await,
        Some((100.0, false))
    );
    assert_eq!(setup.progress(&setup.bob, &first).await, None);
    assert_eq!(setup.progress(&setup.alice, &second).await, None);
}

/// Alice's Handoff on Kitchen at 110 seconds, her Progress written at 100.
async fn alice_at_110(setup: &Setup) {
    let first = setup.episode(0);
    setup.start(&setup.alices, &first, None).await;
    setup.advance(100).await;
    setup
        .wait_for_progress(&setup.alice, &first, (100.0, false))
        .await;
    setup.advance(10).await;
}

#[tokio::test]
async fn a_rejected_replaced_progress_write_does_not_hold_up_the_new_start() {
    let (proxy, setup) = setup_with_proxy().await;
    alice_at_110(&setup).await;

    proxy.reject_progress_writes();
    let started = Instant::now();
    setup.start(&setup.bobs, &setup.episode(1), None).await;
    assert_replaced_without_progress(&setup, started.elapsed()).await;
    // Alice's key was revoked, and her session with it.
    assert_eq!(
        setup.bridge.api().current_user_error(&setup.alices).await,
        SESSION_INVALID
    );
}

#[tokio::test]
async fn a_late_replaced_progress_write_does_not_hold_up_the_new_start() {
    let (proxy, setup) = setup_with_proxy().await;
    alice_at_110(&setup).await;

    // The Library Server takes too long to write the replaced Handoff's Progress.
    proxy.delay_progress_writes(Duration::from_secs(20));
    let started = Instant::now();
    setup.start(&setup.bobs, &setup.episode(1), None).await;
    assert_replaced_without_progress(&setup, started.elapsed()).await;
}

#[tokio::test]
async fn a_late_group_read_for_the_replaced_progress_does_not_hold_up_the_new_start() {
    let setup = setup().await;
    alice_at_110(&setup).await;

    // Kitchen tells where it is too late for the replaced Handoff's write.
    let slow = Fault::SlowPosition(Duration::from_secs(20));
    setup.household.set_fault(&setup.kitchen, slow);
    let started = Instant::now();
    setup.start(&setup.bobs, &setup.episode(1), None).await;
    assert_replaced_without_progress(&setup, started.elapsed()).await;
}

/// Alice's Handoff of episode 0 on Kitchen, `seconds` in, with that Progress written and
/// Kitchen's turn free; returns its stream's URL.
async fn alice_playing(setup: &Setup, seconds: u64) -> String {
    let episode = setup.episode(0);
    setup.start(&setup.alices, &episode, None).await;
    let stream = setup.household.fetched(&setup.kitchen).await.uri;
    setup.advance(seconds).await;
    let progress = (Duration::from_secs(seconds).as_secs_f64(), false);
    setup
        .wait_for_progress(&setup.alice, &episode, progress)
        .await;
    setup.settle().await;
    stream
}

/// Whether `url` answers at all, as a live stream does.
async fn serves(url: &str) -> bool {
    reqwest::get(url).await.unwrap().status().is_success()
}

/// Asserts `url` is gone.
async fn assert_gone(url: &str) {
    let status = reqwest::get(url).await.unwrap().status();
    assert_eq!(status, reqwest::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn takeover_after_a_skip_while_stopped_keeps_the_seek_target() {
    let setup = setup().await;
    let episode = setup.episode(0);
    let old_stream = alice_playing(&setup, 60).await;
    setup.household.stop(&setup.kitchen);
    let playback = setup
        .bridge
        .api()
        .skip_group(&setup.bobs, setup.kitchen.uuid(), Skip::Forward30)
        .await;
    assert_eq!(playback.state, TransportState::Stopped);
    assert_eq!(playback.position, Some(30.0));
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((30.0, false))
    );
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.wait_until_no_handoff().await;
    assert_gone(&old_stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

#[tokio::test]
async fn takeover_by_a_regroup_is_finalized_by_a_replacement_that_wins_the_turn() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let old_stream = alice_playing(&setup, 30).await;
    // Stopped short: an ordinary replacement would write nothing for it.
    setup.household.stop(&setup.kitchen);
    setup.advance_and_settle(30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    // Same coordinator, still loading the old stream: only membership changed.
    let regroup = || setup.household.join(&setup.office, &setup.kitchen);
    let (identity, ()) =
        replace_during_the_takeover_check(&proxy, &setup, regroup, async || {}).await;
    drop(identity);
    assert_gone(&old_stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (30.0, false))
        .await;
    assert_bobs_handoff_listed(&setup).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((30.0, false))
    );
}

#[tokio::test]
async fn unrelated_hints_do_not_spend_a_pending_finished_writes_retries() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let leases = async || setup.household.subscriptions().len() == 4;
    eventually("Kitchen and Office never subscribed", WITHIN, leases).await;
    setup.household.drop_notifications(true);
    // A Library Server outage: every write fails until it clears.
    setup.ended_with_finished_failing(&proxy, usize::MAX).await;
    assert_eq!(setup.handoffs().await, 1);
    for offset in 1..=2 {
        let reads = setup.asked(READ);
        setup.hint(offset).await;
        eventually("a hint never reconciled Kitchen", WITHIN, async || {
            setup.asked(READ) > reads
        })
        .await;
        setup.settle().await;
    }
    assert_eq!(
        proxy.progress_writes_failed(),
        1,
        "hints spent Finished retries"
    );
    assert_eq!(setup.handoffs().await, 1);
    // The outage clears before the next tick: its retry lands.
    proxy.fail_progress_writes(0);
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (EPISODE_DURATIONS[0], true))
        .await;
    setup.wait_until_no_handoff().await;
}

#[tokio::test]
async fn takeover_past_the_items_length_without_an_end_stays_unfinished() {
    takeover_past_the_items_length(false).await;
}

#[tokio::test]
async fn takeover_past_the_items_length_finalized_by_a_replacement_stays_unfinished() {
    takeover_past_the_items_length(true).await;
}

/// Alice's Handoff of episode 0 (600 seconds as its Library Server tells it), resumed at 590,
/// plays on past 600 (the stream is longer): Radio takes over at 605, with no natural end seen.
/// Its final Progress is 605, unfinished, as Audiobookshelf stores it: written by the
/// supervisor, or, `replaced`, by Bob's start that wins the turn while the Takeover's identity
/// check is held.
async fn takeover_past_the_items_length(replaced: bool) {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 590.0, false)
        .await;
    setup.start(&setup.alices, &episode, Some(700.0)).await;
    setup.advance_and_settle(15).await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
    assert_eq!(
        setup.household.position(&setup.kitchen),
        Duration::from_secs(605)
    );
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
    let radio = || {
        let radio = FakeTrack::new("Radio", Duration::from_secs(3600));
        setup.household.play(&setup.kitchen, radio);
    };
    if replaced {
        let (identity, ()) =
            replace_during_the_takeover_check(&proxy, &setup, radio, async || {}).await;
        drop(identity);
    } else {
        radio();
        setup.wait_until_no_handoff().await;
    }
    setup
        .wait_for_progress(&setup.alice, &episode, (605.0, false))
        .await;
}

/// Alice's Handoff at 30 seconds on Kitchen, taken over by Radio while another connection
/// holds the database's write lock: the final Progress lands, removing the Handoff fails.
/// Then Alice's Progress becomes 12 (a second final write would overwrite it) and the old
/// stream plays on Kitchen again. Returns the old stream's URL and the lock, still held.
async fn takeover_whose_end_fails(setup: &mut Setup) -> (String, rusqlite::Connection) {
    let episode = setup.episode(0);
    let old_stream = alice_playing(setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    // Only this test's explicit hint wakes the Bridge; time stands still.
    setup.household.drop_notifications(true);
    let lock = rusqlite::Connection::open(setup.bridge.database_path()).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE;").unwrap();
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.hint(1).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    setup.bridge.wait_for_event(|event| {
        event["message"] == "storage failed" && event["operation"] == "end a Handoff on Takeover"
    });
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&old_stream).await);
    setup
        .set_progress(&setup.alice, &episode, 12.0, false)
        .await;
    let track = FakeTrack {
        uri: old_stream.clone(),
        ..FakeTrack::new("Old stream", Duration::from_secs(3600))
    };
    setup.household.play(&setup.kitchen, track);
    (old_stream, lock)
}

#[tokio::test]
async fn takeover_retries_a_failed_end_without_writing_again_though_the_old_stream_is_back() {
    let mut setup = setup().await;
    let (old_stream, lock) = takeover_whose_end_fails(&mut setup).await;
    lock.execute_batch("ROLLBACK;").unwrap();
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old_stream).await;
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((12.0, false))
    );
}

#[tokio::test]
async fn a_replacement_after_a_failed_takeover_end_writes_no_progress_again() {
    let mut setup = setup().await;
    let (old_stream, lock) = takeover_whose_end_fails(&mut setup).await;
    lock.execute_batch("ROLLBACK;").unwrap();
    setup.start(&setup.bobs, &setup.episode(1), None).await;
    assert_bobs_handoff_listed(&setup).await;
    assert_gone(&old_stream).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (30.0, false))
        .await;
    assert_bobs_handoff_listed(&setup).await;
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((12.0, false))
    );
    // The old supervisor's finalized state is gone with it: the replacement is controlled.
    setup.pause().await;
}

/// Once Takeover's final Progress was written and only removing the Handoff remains, Handoff
/// controls are refused before touching Kitchen or Progress, though the old stream plays
/// again; volume, which needs no Handoff, still works.
#[tokio::test]
async fn controls_after_a_failed_takeover_end_neither_act_nor_write() {
    let mut setup = setup().await;
    let (old_stream, lock) = takeover_whose_end_fails(&mut setup).await;
    let api = setup.bridge.api();
    let kitchen = setup.kitchen.uuid();
    let before = setup.household.actions_of(&setup.kitchen);
    for control in [
        GroupControl::Pause,
        GroupControl::Skip(Skip::Back15),
        GroupControl::Skip(Skip::Forward30),
    ] {
        assert_eq!(
            api.control_error(&setup.bobs, kitchen, control).await,
            NO_HANDOFF,
            "{control:?}"
        );
    }
    // Paused by hand, as the Sonos app would: Resume has something to do, and is refused too.
    setup.household.pause(&setup.kitchen);
    assert_eq!(
        api.control_error(&setup.bobs, kitchen, GroupControl::Resume)
            .await,
        NO_HANDOFF
    );
    assert_eq!(
        setup.household.transport_state(&setup.kitchen),
        "PAUSED_PLAYBACK"
    );
    let sent = |actions: Vec<String>| {
        actions
            .into_iter()
            .filter(|action| !action.contains("#Get"))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        sent(setup.household.actions_of(&setup.kitchen)),
        sent(before),
        "a refused control reached Kitchen"
    );
    assert_eq!(api.set_group_volume(&setup.bobs, kitchen, 20).await, 20);
    // Kitchen unreadable: still refused as no Handoff, before any call to it.
    setup.household.set_fault(&setup.kitchen, Fault::Garbage);
    let calls = setup.household.actions_of(&setup.kitchen).len();
    assert_eq!(
        api.control_error(&setup.bobs, kitchen, GroupControl::Pause)
            .await,
        NO_HANDOFF
    );
    assert_eq!(
        setup.household.actions_of(&setup.kitchen).len(),
        calls,
        "a refused control called Kitchen"
    );
    setup.household.set_fault(&setup.kitchen, Fault::None);
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((12.0, false))
    );
    lock.execute_batch("ROLLBACK;").unwrap();
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old_stream).await;
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((12.0, false))
    );
}

/// Kitchen regrouped (Office joins it) after Alice's Handoff was cached at 30 seconds and
/// stopped there; Takeover waits for Alice's key check while Bob's start wins Kitchen's turn,
/// finding it with no source (`unreadable`: its position read held, never answering). The
/// replacement still writes Alice's final Progress from the cache.
async fn regroup_then_replacement_on(unreadable: bool) {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let old_stream = alice_playing(&setup, 30).await;
    setup.household.stop(&setup.kitchen);
    setup.advance_and_settle(30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    let regroup = || setup.household.join(&setup.office, &setup.kitchen);
    let (identity, held) = replace_during_the_takeover_check(&proxy, &setup, regroup, async || {
        if unreadable {
            Some(
                setup
                    .household
                    .hold_next_call(&setup.kitchen, "GetPositionInfo"),
            )
        } else {
            setup.household.select_source(&setup.kitchen, "");
            None
        }
    })
    .await;
    drop((held, identity));
    assert_gone(&old_stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

#[tokio::test]
async fn takeover_by_regroup_writes_the_cached_position_when_a_replacement_finds_no_source() {
    regroup_then_replacement_on(false).await;
}

#[tokio::test]
async fn takeover_by_regroup_writes_the_cached_position_when_a_replacement_cannot_read() {
    regroup_then_replacement_on(true).await;
}

/// Kitchen plays Radio after Alice's Handoff was cached at 30 seconds (the sentinel 11 stored
/// since); the Takeover the hint asks for waits for Alice's key check while Bob's start wins
/// Kitchen's turn, finding Kitchen with no source (`unreadable`: its position read held, never
/// answering). The Radio read is still Takeover: the replacement writes Alice's cached 30
/// before it plays Bob's stream, and Alice's stream is gone.
async fn foreign_then_replacement_on(unreadable: bool) {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let old_stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    let radio = || {
        let track = FakeTrack::new("Radio", Duration::from_secs(3600));
        setup.household.play(&setup.kitchen, track);
    };
    let (identity, held) = replace_during_the_takeover_check(&proxy, &setup, radio, async || {
        if unreadable {
            Some(
                setup
                    .household
                    .hold_next_call(&setup.kitchen, "GetPositionInfo"),
            )
        } else {
            setup.household.select_source(&setup.kitchen, "");
            None
        }
    })
    .await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
    drop((held, identity));
    assert_gone(&old_stream).await;
    let new_stream = setup.household.uri(&setup.kitchen).unwrap();
    assert_ne!(new_stream, old_stream);
    assert!(serves(&new_stream).await);
}

#[tokio::test]
async fn takeover_by_a_foreign_source_writes_the_cached_position_when_a_replacement_finds_none() {
    foreign_then_replacement_on(false).await;
}

#[tokio::test]
async fn takeover_by_a_foreign_source_writes_the_cached_position_when_a_replacement_cannot_read() {
    foreign_then_replacement_on(true).await;
}

/// Alice's Handoff played to its end, its Finished write failed once and still pending; then
/// Kitchen plays Radio, and while the Takeover checks Alice's key, Kitchen's source is cleared
/// and Bob's start wins Kitchen's turn. The replacement makes the pending Finished write.
#[tokio::test]
async fn takeover_with_a_finished_write_pending_is_finished_by_a_replacement_finding_no_source() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup.ended_with_finished_failing(&proxy, 1).await;
    let old_stream = setup.household.uri(&setup.kitchen).unwrap();
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
    let radio = || {
        let track = FakeTrack::new("Radio", Duration::from_secs(3600));
        setup.household.play(&setup.kitchen, track);
    };
    let (identity, ()) = replace_during_the_takeover_check(&proxy, &setup, radio, async || {
        setup.household.select_source(&setup.kitchen, "");
    })
    .await;
    setup
        .wait_for_progress(&setup.alice, &episode, (EPISODE_DURATIONS[0], true))
        .await;
    drop(identity);
    assert_gone(&old_stream).await;
}

/// As [`foreign_then_replacement_on`], but Kitchen plays Alice's exact old stream again and
/// stops there, short of the end, before Bob's start reads it: that read clears the Radio
/// evidence, so the replacement judges the stopped Group as any other and writes nothing over
/// the sentinel 11 (Takeover would write the cached 30).
#[tokio::test]
async fn a_replacement_reading_the_exact_stream_again_drops_foreign_source_evidence() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let old_stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    let writes = proxy.progress_writes();
    let radio = || {
        let track = FakeTrack::new("Radio", Duration::from_secs(3600));
        setup.household.play(&setup.kitchen, track);
    };
    let (identity, ()) = replace_during_the_takeover_check(&proxy, &setup, radio, async || {
        let track = FakeTrack {
            uri: old_stream.clone(),
            ..FakeTrack::new("Old stream", Duration::from_secs(3600))
        };
        setup.household.play(&setup.kitchen, track);
        setup.household.stop(&setup.kitchen);
    })
    .await;
    drop(identity);
    assert_gone(&old_stream).await;
    assert_eq!(proxy.progress_writes(), writes, "the replacement wrote");
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((11.0, false))
    );
}

/// Kitchen, still playing the old stream at 605 seconds of a 600-second Item whose length it
/// doesn't tell, regroups; Bob's start wins while Takeover checks Alice's key. Takeover's
/// final Progress is 605, never Finished. The Bridge read and cached 605 once Kitchen passed
/// the Item's end, so this doesn't tell the fresh position from the cached one.
#[tokio::test]
async fn takeover_by_regroup_while_playing_is_never_finished_when_a_replacement_wins() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 590.0, false)
        .await;
    setup.start(&setup.alices, &episode, None).await;
    setup.advance_and_settle(15).await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
    assert_eq!(
        setup.household.position(&setup.kitchen),
        Duration::from_secs(605)
    );
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
    let regroup = || setup.household.join(&setup.office, &setup.kitchen);
    let (identity, ()) =
        replace_during_the_takeover_check(&proxy, &setup, regroup, async || {}).await;
    drop(identity);
    setup
        .wait_for_progress(&setup.alice, &episode, (605.0, false))
        .await;
}

/// As before, but notifications are dropped and Bob starts right after Office joins, before
/// supervision reads the regroup: the start's own complete topology read is the Takeover
/// evidence for Alice's Handoff, so its final Progress is 605, never Finished, and Bob's stream
/// plays.
#[tokio::test]
async fn takeover_seen_only_by_a_starts_topology_read_is_never_finished() {
    let (_proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 590.0, false)
        .await;
    setup.start(&setup.alices, &episode, None).await;
    setup.advance_and_settle(15).await;
    let old = setup.household.uri(&setup.kitchen).unwrap();
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
    assert_eq!(setup.household.position(&setup.kitchen).as_secs(), 605);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((590.0, false))
    );
    setup.household.drop_notifications(true);
    setup.household.join(&setup.office, &setup.kitchen);
    setup
        .bridge
        .api()
        .start_handoff_from_start(&setup.bobs, &setup.episode(1), setup.kitchen.uuid())
        .await;
    assert_gone(&old).await;
    assert_bobs_handoff_listed(&setup).await;
    let new = setup.household.uri(&setup.kitchen).unwrap();
    assert_ne!(new, old);
    assert!(serves(&new).await);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((605.0, false))
    );
}

/// Alice's start takes the baseline of her Handoff X, then its topology read is held; Office
/// joins and Bob's start replaces X with Y, which plays on to 905 of 900. Released, Alice's
/// read is complete and changed against X's baseline, but X is gone: Y is replaced as usual,
/// Finished, not as a Takeover.
#[tokio::test]
async fn a_starts_regroup_evidence_never_applies_to_a_later_handoff() {
    let (_proxy, setup) = setup_with_proxy().await;
    setup.start(&setup.alices, &setup.episode(0), None).await;
    setup.advance(15).await;
    let x = setup.household.uri(&setup.kitchen).unwrap();
    setup
        .set_progress(&setup.bob, &setup.episode(1), 890.0, false)
        .await;
    setup.household.drop_notifications(true);
    let mut held = setup
        .household
        .hold_next_call(&setup.kitchen, "GetZoneGroupState");
    let api = setup.bridge.api();
    let third = setup.episode(2);
    let alices_start = api.start_handoff(&setup.alices, &third, setup.kitchen.uuid());
    let bobs_start = async {
        tokio::time::timeout(Duration::from_secs(3), held.arrived())
            .await
            .expect("Alice's start never read the topology");
        setup.household.join(&setup.office, &setup.kitchen);
        setup
            .bridge
            .api()
            .start_handoff(&setup.bobs, &setup.episode(1), setup.kitchen.uuid())
            .await;
        setup.household.fetched(&setup.kitchen).await;
        let y = setup.household.uri(&setup.kitchen).unwrap();
        assert_ne!(y, x);
        setup.clock.advance(Duration::from_secs(15));
        assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
        assert_eq!(setup.household.position(&setup.kitchen).as_secs(), 905);
        held.release();
        y
    };
    let (_, y) = tokio::join!(alices_start, bobs_start);
    assert_gone(&x).await;
    assert_gone(&y).await;
    assert_eq!(
        setup
            .progress(&setup.alice, &setup.episode(0))
            .await
            .map(|(_, finished)| finished),
        Some(false)
    );
    assert_eq!(
        setup.progress(&setup.bob, &setup.episode(1)).await,
        Some((905.0, true))
    );
}

/// Alice's Handoff baselined {Kitchen, Bedroom} and plays on to 605 of 600, unseen; Bedroom's
/// topology turns malformed, so Bob's start reads an incomplete topology leaving it out. That
/// is no Takeover evidence: Bob's start replaces Alice's Handoff as usual, Finished.
#[tokio::test]
async fn a_starts_incomplete_topology_read_is_never_takeover_evidence() {
    let (_proxy, setup) = setup_with_proxy().await;
    let bedroom = setup.household.add_player("Bedroom");
    setup.household.join(&bedroom, &setup.kitchen);
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 590.0, false)
        .await;
    setup.start(&setup.alices, &episode, None).await;
    setup.advance_and_settle(15).await;
    assert_eq!(setup.household.position(&setup.kitchen).as_secs(), 605);
    setup.household.drop_notifications(true);
    setup
        .household
        .set_fault(&bedroom, Fault::MalformedTopology);
    setup
        .bridge
        .api()
        .start_handoff_from_start(&setup.bobs, &setup.episode(1), setup.kitchen.uuid())
        .await;
    assert_bobs_handoff_listed(&setup).await;
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((605.0, true))
    );
}

/// Kitchen regroups while playing the old stream, cached at 30 seconds; Takeover waits for
/// Alice's key check, and Kitchen plays on to 40 seconds, unseen by the Bridge, before Bob's
/// start wins Kitchen's turn. The replacement writes Alice's final Progress from the position
/// it reads, not the cache.
#[tokio::test]
async fn takeover_by_regroup_writes_the_fresh_position_when_a_replacement_wins() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let old_stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    let regroup = || setup.household.join(&setup.office, &setup.kitchen);
    let (identity, ()) = replace_during_the_takeover_check(&proxy, &setup, regroup, async || {
        // Not `advance`: the supervisor, waiting for the key check, is not there to follow.
        setup.clock.advance(Duration::from_secs(10));
        assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
        assert_eq!(
            setup.household.position(&setup.kitchen),
            Duration::from_secs(40)
        );
    })
    .await;
    drop(identity);
    assert_gone(&old_stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (40.0, false))
        .await;
    assert_bobs_handoff_listed(&setup).await;
}

/// Bedroom leaves Kitchen's Group, Kitchen staying coordinator: fewer members, all of them
/// known, is a regroup on its own.
#[tokio::test]
async fn takeover_by_a_member_leaving_under_the_same_coordinator() {
    let setup = setup().await;
    let bedroom = setup.household.add_player("Bedroom");
    setup.household.join(&bedroom, &setup.kitchen);
    let old_stream = alice_playing(&setup, 30).await;
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.leave(&bedroom);
    setup.wait_until_no_handoff().await;
    assert_gone(&old_stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

/// A topology read that never answers (Kitchen's held, Office hanging) is no verdict: the
/// cadence visit still reads Kitchen and writes, and the Handoff stays.
#[tokio::test]
async fn a_topology_read_that_fails_does_not_cost_a_cadence_write() {
    let mut setup = setup_without_subscriptions().await;
    let episode = setup.episode(0);
    alice_playing(&setup, 30).await;
    setup.household.set_fault(&setup.office, Fault::Hang);
    let mut gate = setup
        .household
        .hold_next_call(&setup.kitchen, "GetZoneGroupState");
    setup.advance(30).await;
    gate.arrived().await;
    setup
        .bridge
        .wait_for_event(|event| event["message"] == "Sonos event topology timed out");
    setup
        .wait_for_progress(&setup.alice, &episode, (60.0, false))
        .await;
    gate.release();
    assert_eq!(setup.handoffs().await, 1);
}

#[tokio::test]
async fn takeover_by_a_source_selected_without_a_track_ends_but_no_source_does_not() {
    let setup = setup().await;
    let episode = setup.episode(0);
    let old_stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    // Neither a track nor a source: no evidence of anything, so no Takeover.
    setup.household.select_source(&setup.kitchen, "");
    setup.advance_and_settle(30).await;
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&old_stream).await);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((11.0, false))
    );
    // A line-in selected: no track, but a foreign source.
    setup
        .household
        .select_source(&setup.kitchen, "x-rincon-stream:RINCON_FAKE00000101400");
    setup.wait_until_no_handoff().await;
    assert_gone(&old_stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

#[tokio::test]
async fn takeover_by_replacing_a_member_under_the_same_coordinator_ends_only_that_group() {
    let setup = setup().await;
    // Players added after the Bridge's search are known only as members, never coordinators.
    let (bedroom, den) = (
        setup.household.add_player("Bedroom"),
        setup.household.add_player("Den"),
    );
    setup.household.join(&bedroom, &setup.kitchen);
    setup.start(&setup.alices, &setup.episode(0), None).await;
    let old_stream = setup.household.fetched(&setup.kitchen).await.uri;
    setup
        .bridge
        .api()
        .start_handoff(&setup.bobs, &setup.episode(1), setup.office.uuid())
        .await;
    setup.household.fetched(&setup.office).await;
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), (30.0, false))
        .await;
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (30.0, false))
        .await;
    setup.settle().await;
    setup.household.drop_notifications(true);
    setup.advance(7).await;
    // Kitchen still coordinates two players; only who they are changed.
    setup.household.leave(&bedroom);
    setup.household.join(&den, &setup.kitchen);
    setup.hint(1).await;
    eventually("Kitchen's Handoff stayed active", WITHIN, async || {
        let handoffs = setup.bridge.api().handoffs(&setup.bobs).await;
        handoffs.len() == 1 && handoffs[0].group == setup.office.uuid()
    })
    .await;
    assert_gone(&old_stream).await;
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), (37.0, false))
        .await;
    setup.advance(23).await;
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (60.0, false))
        .await;
}

#[tokio::test]
async fn an_empty_topology_keeps_the_handoff_and_its_progress_until_it_recovers() {
    let setup = setup().await;
    let episode = setup.episode(0);
    let old_stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(true);
    let topology_reads = || {
        let read = "ZoneGroupTopology#GetZoneGroupState";
        setup.household.asked(&setup.kitchen, read) + setup.household.asked(&setup.office, read)
    };
    let reads = topology_reads();
    // Every player answers, validly, that there is no Group at all; Kitchen plays on.
    setup
        .household
        .set_fault(&setup.kitchen, Fault::EmptyTopology);
    setup
        .household
        .set_fault(&setup.office, Fault::EmptyTopology);
    setup.hint(1).await;
    // The hint's topology read, then the playback read's own (which finds no coordinator).
    eventually(
        "the hint never read the topology twice",
        WITHIN,
        async || topology_reads() >= reads + 2,
    )
    .await;
    // Once a turn-taking request is done, so is whatever the hint did holding the turn; the
    // request itself fails without a topology.
    let authorization = format!("Bearer {}", setup.bobs.token.expose());
    let response = setup
        .bridge
        .api()
        .post(
            "/api/groups/volume",
            Some(&authorization),
            serde_json::json!({"group": setup.kitchen.uuid(), "volume": 20}),
        )
        .await;
    assert!(!response.status().is_success());
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&old_stream).await);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((11.0, false))
    );
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
    // The topology recovers: the next tick writes where Kitchen is.
    setup.household.set_fault(&setup.kitchen, Fault::None);
    setup.household.set_fault(&setup.office, Fault::None);
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (60.0, false))
        .await;
    assert_eq!(setup.handoffs().await, 1);
}

/// A topology listing Kitchen twice in its own, otherwise unchanged Group is no regroup: the
/// Handoff, its stream and Alice's Progress stay.
#[tokio::test]
async fn a_member_listed_twice_does_not_end_a_handoff() {
    let setup = setup().await;
    let episode = setup.episode(0);
    let old_stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(true);
    let topology_reads = || {
        let read = "ZoneGroupTopology#GetZoneGroupState";
        setup.household.asked(&setup.kitchen, read) + setup.household.asked(&setup.office, read)
    };
    let (reads, playback_reads) = (topology_reads(), setup.asked(READ));
    setup
        .household
        .set_fault(&setup.kitchen, Fault::DuplicateTopologyMember);
    setup.hint(1).await;
    // The hint reads the topology, decides on it, then reads Kitchen's playback.
    eventually(
        "the hint never read the topology, then Kitchen",
        WITHIN,
        async || topology_reads() > reads && setup.asked(READ) > playback_reads,
    )
    .await;
    // Once a turn-taking request is done, so is whatever the hint did holding the turn.
    setup.settle().await;
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&old_stream).await);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((11.0, false))
    );
}

/// A topology leaving out a player it can't parse (Bedroom's UUID malformed, beside Kitchen's
/// valid Group) is no verdict, though Kitchen's Group looks smaller: the Handoff, its stream
/// and Alice's Progress stay. Complete again, Bedroom genuinely leaving ends it.
#[tokio::test]
async fn takeover_ignores_an_incomplete_topology_until_a_complete_regroup() {
    let setup = setup().await;
    let bedroom = setup.household.add_player("Bedroom");
    setup.household.join(&bedroom, &setup.kitchen);
    let old_stream = alice_playing(&setup, 30).await;
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(true);
    setup
        .household
        .set_fault(&bedroom, Fault::MalformedTopology);
    let reads = setup.asked(READ);
    setup.hint(1).await;
    eventually("the hint never read Kitchen", WITHIN, async || {
        setup.asked(READ) > reads
    })
    .await;
    setup.settle().await;
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&old_stream).await);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((11.0, false))
    );
    setup.household.set_fault(&bedroom, Fault::None);
    setup.household.leave(&bedroom);
    setup.hint(2).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old_stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

/// A start played by an incomplete topology (Bedroom, in Kitchen's Group, left out) takes no
/// membership baseline from it: the first complete read, with Bedroom in the Group, is the
/// baseline, not a regroup. A genuine regroup after it still ends the Handoff.
#[tokio::test]
async fn takeover_baselines_membership_only_from_a_complete_topology() {
    let setup = setup().await;
    let bedroom = setup.household.add_player("Bedroom");
    setup.household.join(&bedroom, &setup.kitchen);
    setup
        .household
        .set_fault(&bedroom, Fault::MalformedTopology);
    let old_stream = alice_playing(&setup, 30).await;
    setup.household.drop_notifications(true);
    setup.household.set_fault(&bedroom, Fault::None);
    let reads = setup.asked(READ);
    setup.hint(1).await;
    eventually("the hint never read Kitchen", WITHIN, async || {
        setup.asked(READ) > reads
    })
    .await;
    setup.settle().await;
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&old_stream).await);
    setup.household.leave(&bedroom);
    setup.hint(2).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old_stream).await;
}

/// A Seek on its way while a source is selected outside the App lands on that source: the
/// skip is refused once the Group is read playing something else, no Progress is written for
/// it, and Takeover writes the old stream's last reliable position, not the Seek's target.
#[tokio::test]
async fn takeover_never_credits_a_seek_that_landed_on_a_foreign_source() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let stream = alice_playing(&setup, 30).await;
    setup.household.drop_notifications(true);
    let writes = proxy.progress_writes();
    let mut held = setup.household.hold_next_call(&setup.kitchen, "Seek");
    let api = setup.bridge.api();
    let skip = api.control_error(
        &setup.bobs,
        setup.kitchen.uuid(),
        GroupControl::Skip(Skip::Forward30),
    );
    let switch = async {
        held.arrived().await;
        setup.household.play(
            &setup.kitchen,
            FakeTrack::new("Radio", Duration::from_secs(3600)),
        );
        held.release();
    };
    let (refused, ()) = tokio::join!(skip, switch);
    assert_eq!(refused, NO_HANDOFF);
    // The Seek did land on Radio; nothing undoes that.
    assert_eq!(setup.household.position(&setup.kitchen).as_secs(), 60);
    assert_eq!(proxy.progress_writes(), writes, "the skip wrote Progress");
    setup.hint(1).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&stream).await;
    // Not the foreign Seek's target.
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

/// Alice's Handoff on Kitchen, cached at 30 seconds, the sentinel 11 stored since; with
/// notifications dropped, the tick at 60 seconds waits for Alice's key check, held, before its
/// supervisor reads Kitchen. Returns the stream and the held check.
async fn tick_checking_the_key(proxy: &LibraryProxy, setup: &Setup) -> (String, HeldAnswer) {
    let stream = alice_playing(setup, 30).await;
    let episode = setup.episode(0);
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(true);
    let mut identity = proxy.hold_next_identity_answer();
    setup.advance(30).await;
    identity.answered().await;
    (stream, identity)
}

/// After a control read Radio on Kitchen during [`tick_checking_the_key`], Kitchen's source is
/// cleared before the supervisor could read Radio itself, and the key check is released: the
/// control's read is the only Takeover evidence, so the Handoff ends with `expected` written
/// over the sentinel, and its stream is gone.
async fn ends_on_the_controls_evidence(
    setup: &Setup,
    stream: &str,
    identity: HeldAnswer,
    expected: (f64, bool),
) {
    setup.household.select_source(&setup.kitchen, "");
    identity.release();
    setup.wait_until_no_handoff().await;
    assert_gone(stream).await;
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), expected)
        .await;
}

/// Kitchen plays Radio before Bob's pause reads it: refused, nothing sent or written, and the
/// Radio read ends the Handoff with the cached 30.
#[tokio::test]
async fn takeover_seen_by_a_refused_control_before_acting_survives_a_cleared_source() {
    let (proxy, setup) = setup_with_proxy().await;
    let (stream, identity) = tick_checking_the_key(&proxy, &setup).await;
    let (writes, pauses) = (proxy.progress_writes(), setup.asked("AVTransport#Pause"));
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    let api = setup.bridge.api();
    let refused = api.control_error(&setup.bobs, setup.kitchen.uuid(), GroupControl::Pause);
    assert_eq!(refused.await, NO_HANDOFF);
    assert_eq!(setup.asked("AVTransport#Pause"), pauses);
    assert_eq!(proxy.progress_writes(), writes, "the pause wrote Progress");
    ends_on_the_controls_evidence(&setup, &stream, identity, (30.0, false)).await;
}

/// Kitchen plays Radio while Bob's forward skip waits for the Item's length: its read after
/// the length refuses it before any Seek, nothing written, and that read ends the Handoff with
/// the skip's own earlier read of the old stream, 60, not the cached 30.
#[tokio::test]
async fn takeover_seen_by_a_skip_after_the_length_survives_a_cleared_source() {
    let (proxy, setup) = setup_with_proxy().await;
    let (stream, identity) = tick_checking_the_key(&proxy, &setup).await;
    let (writes, seeks) = (proxy.progress_writes(), setup.asked("AVTransport#Seek"));
    let mut length = proxy.hold_next_item_answer();
    let api = setup.bridge.api();
    let skip = api.control_error(
        &setup.bobs,
        setup.kitchen.uuid(),
        GroupControl::Skip(Skip::Forward30),
    );
    let switch = async {
        length.answered().await;
        setup.household.play(
            &setup.kitchen,
            FakeTrack::new("Radio", Duration::from_secs(3600)),
        );
        length.release();
    };
    let (refused, ()) = tokio::join!(skip, switch);
    assert_eq!(refused, NO_HANDOFF);
    assert_eq!(setup.asked("AVTransport#Seek"), seeks);
    assert_eq!(proxy.progress_writes(), writes, "the skip wrote Progress");
    ends_on_the_controls_evidence(&setup, &stream, identity, (60.0, false)).await;
}

/// Kitchen plays Radio while Bob's Seek is on its way: the Seek lands on Radio, its read after
/// refuses the skip, nothing written, and that read ends the Handoff with the skip's own read
/// of the old stream before the Seek, 60: neither the cached 30 nor the Seek's target, 90.
#[tokio::test]
async fn takeover_seen_by_a_refused_seek_survives_a_cleared_source() {
    let (proxy, setup) = setup_with_proxy().await;
    let (stream, identity) = tick_checking_the_key(&proxy, &setup).await;
    let writes = proxy.progress_writes();
    let mut held = setup.household.hold_next_call(&setup.kitchen, "Seek");
    let api = setup.bridge.api();
    let skip = api.control_error(
        &setup.bobs,
        setup.kitchen.uuid(),
        GroupControl::Skip(Skip::Forward30),
    );
    let switch = async {
        held.arrived().await;
        setup.household.play(
            &setup.kitchen,
            FakeTrack::new("Radio", Duration::from_secs(3600)),
        );
        held.release();
    };
    let (refused, ()) = tokio::join!(skip, switch);
    assert_eq!(refused, NO_HANDOFF);
    // From 60 seconds, landed on Radio.
    assert_eq!(setup.household.position(&setup.kitchen).as_secs(), 90);
    assert_eq!(proxy.progress_writes(), writes, "the skip wrote Progress");
    ends_on_the_controls_evidence(&setup, &stream, identity, (60.0, false)).await;
}

/// Bob's skip reads Kitchen at 60 on the old stream, cached at 30 during
/// [`tick_checking_the_key`]; its Seek applies there, to 90, but the read after it fails. The
/// skip fails, writes nothing and, the read failing alone, ends nothing. Radio then ends the
/// Handoff with the skip's own read, 60: neither the cached 30 nor the unverified target.
#[tokio::test]
async fn a_skip_whose_read_after_the_seek_fails_never_credits_its_target() {
    let (proxy, setup) = setup_with_proxy().await;
    let (stream, identity) = tick_checking_the_key(&proxy, &setup).await;
    let writes = proxy.progress_writes();
    let mut held = setup.household.hold_next_call(&setup.kitchen, "Seek");
    let api = setup.bridge.api();
    let skip = api.control_error(
        &setup.bobs,
        setup.kitchen.uuid(),
        GroupControl::Skip(Skip::Forward30),
    );
    let fault = async {
        held.arrived().await;
        setup
            .household
            .set_fault(&setup.kitchen, Fault::FailTransportInfo);
        held.release();
    };
    let (failed, ()) = tokio::join!(skip, fault);
    assert_eq!(failed, GROUP_FAILED);
    assert_eq!(setup.household.position(&setup.kitchen).as_secs(), 90);
    assert_eq!(
        setup.household.uri(&setup.kitchen).as_deref(),
        Some(stream.as_str())
    );
    assert_eq!(proxy.progress_writes(), writes, "the skip wrote Progress");
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&stream).await);
    setup.household.set_fault(&setup.kitchen, Fault::None);
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    identity.release();
    setup.wait_until_no_handoff().await;
    assert_gone(&stream).await;
    setup
        .wait_for_progress(&setup.alice, &setup.episode(0), (60.0, false))
        .await;
}

/// Kitchen plays Radio while Bob's Pause is on its way: the Pause pauses Radio, and Bob's
/// pause writes where the Handoff reliably was just before (60), not Radio's position. Its
/// read of Radio after the Pause ends the Handoff with that 60 over a new sentinel.
#[tokio::test]
async fn takeover_seen_by_a_pause_after_pausing_survives_a_cleared_source() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let (stream, identity) = tick_checking_the_key(&proxy, &setup).await;
    let mut held = setup.household.hold_next_call(&setup.kitchen, "Pause");
    let api = setup.bridge.api();
    let pause = api.pause_group(&setup.bobs, setup.kitchen.uuid());
    let switch = async {
        held.arrived().await;
        setup.household.play(
            &setup.kitchen,
            FakeTrack::new("Radio", Duration::from_secs(3600)),
        );
        held.release();
    };
    let (paused, ()) = tokio::join!(pause, switch);
    assert_eq!(paused.state, TransportState::Paused);
    assert_eq!(paused.position, Some(60.0));
    assert_eq!(setup.household.position(&setup.kitchen).as_secs(), 0);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((60.0, false))
    );
    setup
        .set_progress(&setup.alice, &episode, 12.0, false)
        .await;
    ends_on_the_controls_evidence(&setup, &stream, identity, (60.0, false)).await;
}

/// A hint finds Radio on Kitchen; while Alice's key is checked, Kitchen stops telling its
/// playback. The failed re-read is no restoration: the Radio read stays Takeover evidence, so
/// the Handoff ends with the cached 30 and its stream is gone.
#[tokio::test]
async fn takeover_evidence_survives_a_failed_read_during_the_identity_check() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(true);
    let mut identity = proxy.hold_next_identity_answer();
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.hint(1).await;
    identity.answered().await;
    setup
        .household
        .set_fault(&setup.kitchen, Fault::FailTransportInfo);
    identity.release();
    setup.wait_until_no_handoff().await;
    assert_gone(&stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

/// A hint finds Radio on Kitchen; while Alice's key is checked (the turn let go), Kitchen's
/// source is cleared. The Radio read stays Takeover evidence: no read of the exact stream
/// restored it, so the Handoff ends with the cached 30 and its stream is gone.
#[tokio::test]
async fn takeover_evidence_survives_an_empty_read_during_the_identity_check() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(true);
    let mut identity = proxy.hold_next_identity_answer();
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.hint(1).await;
    identity.answered().await;
    setup.household.select_source(&setup.kitchen, "");
    identity.release();
    setup.wait_until_no_handoff().await;
    assert_gone(&stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (30.0, false))
        .await;
}

/// As above, but Kitchen plays the exact old stream again before the re-read: that restores
/// it, so the Handoff stays, its stream is served, and the hint writes nothing.
#[tokio::test]
async fn takeover_evidence_is_cleared_by_the_exact_stream_read_again() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(true);
    let writes = proxy.progress_writes();
    let mut identity = proxy.hold_next_identity_answer();
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.hint(1).await;
    identity.answered().await;
    let reads = setup.asked(READ_POSITION);
    let track = FakeTrack {
        uri: stream.clone(),
        ..FakeTrack::new("Old stream", Duration::from_secs(3600))
    };
    setup.household.play(&setup.kitchen, track);
    identity.release();
    eventually("Kitchen was never read again", WITHIN, async || {
        setup.asked(READ_POSITION) > reads
    })
    .await;
    setup.settle().await;
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&stream).await);
    assert_eq!(
        proxy.progress_writes(),
        writes,
        "restoration wrote Progress"
    );
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((11.0, false))
    );
    // The restoration reset the Radio evidence: a later empty source alone is no Takeover.
    let reads = setup.asked(READ_POSITION);
    setup.household.select_source(&setup.kitchen, "");
    setup.hint(2).await;
    eventually("Kitchen was never read for the hint", WITHIN, async || {
        setup.asked(READ_POSITION) > reads
    })
    .await;
    setup.settle().await;
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&stream).await);
    assert_eq!(proxy.progress_writes(), writes);
}

/// A hint finds Radio on Kitchen; while Alice's key is checked, Kitchen plays the exact old
/// stream again and Bob pauses it there: the control read it, which clears the Radio
/// evidence, so the empty re-read after it is no Takeover and the Handoff stays.
#[tokio::test]
async fn takeover_evidence_is_cleared_by_a_control_during_the_identity_check() {
    let (proxy, setup) = setup_with_proxy().await;
    let stream = alice_playing(&setup, 30).await;
    setup.household.drop_notifications(true);
    let mut identity = proxy.hold_next_identity_answer();
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.hint(1).await;
    identity.answered().await;
    let track = FakeTrack {
        uri: stream.clone(),
        ..FakeTrack::new("Old stream", Duration::from_secs(3600))
    };
    setup.household.play(&setup.kitchen, track);
    setup.pause().await;
    let reads = setup.asked(READ_POSITION);
    setup.household.select_source(&setup.kitchen, "");
    identity.release();
    eventually("Kitchen was never read again", WITHIN, async || {
        setup.asked(READ_POSITION) > reads
    })
    .await;
    setup.settle().await;
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&stream).await);
}

/// A hint finds Radio on Kitchen; while Alice's key is checked, the database is locked, so
/// the reconciliation can't look the Handoff up again and is cut short; Kitchen's source is
/// then cleared. The Radio read stays evidence for the next reconciliation, at the tick, which
/// ends the Handoff with the cached 30, unless (`restored`) Kitchen played the exact old
/// stream again in between and a control read it there: then the tick's failed read is no
/// Takeover, and the Handoff stays.
async fn evidence_after_a_storage_failure(restored: bool) {
    let (proxy, mut setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(true);
    let mut identity = proxy.hold_next_identity_answer();
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.hint(1).await;
    identity.answered().await;
    let lock = rusqlite::Connection::open(setup.bridge.database_path()).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    identity.release();
    setup.bridge.wait_for_event(|event| {
        event["message"] == "storage failed"
            && event["operation"] == "look up a supervised Group's Handoff"
    });
    setup.household.select_source(&setup.kitchen, "");
    lock.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(setup.handoffs().await, 1);
    if restored {
        let track = FakeTrack {
            uri: stream.clone(),
            ..FakeTrack::new("Old stream", Duration::from_secs(3600))
        };
        setup.household.play(&setup.kitchen, track);
        setup.pause().await;
        setup
            .household
            .set_fault(&setup.kitchen, Fault::FailTransportInfo);
    }
    let reads = setup.asked(READ);
    setup.advance(30).await;
    if restored {
        eventually("Kitchen was never read at the tick", WITHIN, async || {
            setup.asked(READ) > reads
        })
        .await;
        setup.settle().await;
        assert_eq!(setup.handoffs().await, 1);
        assert!(serves(&stream).await);
    } else {
        setup.wait_until_no_handoff().await;
        assert_gone(&stream).await;
        setup
            .wait_for_progress(&setup.alice, &episode, (30.0, false))
            .await;
    }
}

// Multi-threaded: the proxy relays Alice's held key check while the test waits on the log.
#[tokio::test(flavor = "multi_thread")]
async fn takeover_evidence_survives_a_reconciliation_cut_short_by_storage() {
    evidence_after_a_storage_failure(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn takeover_evidence_is_cleared_by_a_control_reading_the_exact_stream() {
    evidence_after_a_storage_failure(true).await;
}

/// No GENA leases. A read near the end of the Item finds Radio on Kitchen; the
/// reconciliation it asks for reads the topology first, and before it reads Kitchen again,
/// Kitchen's source is cleared. The Radio read is still Takeover: the cached 590 (not Radio's
/// position, not Finished) is written over the sentinel 11, and the Handoff ends.
#[tokio::test]
async fn takeover_seen_near_the_end_survives_a_cleared_source_before_reconciliation() {
    let mut setup = setup_without_subscriptions().await;
    let episode = setup.episode(0);
    alice_read_at(&setup, 590.0, 0).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    let stream = setup.household.fetched(&setup.kitchen).await.uri;
    let mut position = setup
        .household
        .hold_next_call(&setup.kitchen, "GetPositionInfo");
    setup.advance(5).await;
    position.arrived().await;
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    let mut topology = setup
        .household
        .hold_next_call(&setup.kitchen, "GetZoneGroupState");
    let fallback = setup
        .household
        .hold_next_call(&setup.office, "GetZoneGroupState");
    position.release();
    setup.bridge.wait_for_event(|event| {
        event["message"] == "a supervision read found a foreign source; reconciling Takeover"
    });
    topology.arrived().await;
    setup.household.select_source(&setup.kitchen, "");
    topology.release();
    fallback.release();
    setup.wait_until_no_handoff().await;
    assert_gone(&stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (590.0, false))
        .await;
}

/// As above, with Kitchen stopped at the end of the Item and its Finished write pending: that
/// write's key check, held, comes after the read that found Kitchen stopped; the visit that
/// made it then finds Radio at the same seam, and its reconciliation finds Kitchen's source
/// cleared. The pending Finished is still written, and the Handoff ends.
#[tokio::test]
async fn takeover_seen_with_a_finished_write_pending_survives_a_cleared_source() {
    let abs = Audiobookshelf::shared();
    let proxy = LibraryProxy::to(abs.base_url()).await;
    let mut setup = setup_on(abs, &proxy.url(), false).await;
    let episode = setup.episode(0);
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    let stream = setup.household.fetched(&setup.kitchen).await.uri;
    setup.advance(590).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (590.0, false))
        .await;
    setup.advance_and_settle(5).await;
    setup.read_every_second(4).await;
    setup.settle().await;
    let mut identity = proxy.hold_next_identity_answer();
    let checks = proxy.identity_requests();
    setup.advance_and_read(1).await;
    assert_eq!(setup.household.transport_state(&setup.kitchen), "STOPPED");
    // Near the end the stopped read asks nothing; the Finished write it leaves due does.
    identity.answered().await;
    assert_eq!(proxy.identity_requests(), checks + 1);
    let mut position = setup
        .household
        .hold_next_call(&setup.kitchen, "GetPositionInfo");
    identity.release();
    position.arrived().await;
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    let mut topology = setup
        .household
        .hold_next_call(&setup.kitchen, "GetZoneGroupState");
    let fallback = setup
        .household
        .hold_next_call(&setup.office, "GetZoneGroupState");
    position.release();
    setup.bridge.wait_for_event(|event| {
        event["message"] == "a supervision read found a foreign source; reconciling Takeover"
    });
    topology.arrived().await;
    setup.household.select_source(&setup.kitchen, "");
    topology.release();
    fallback.release();
    setup.wait_until_no_handoff().await;
    assert_gone(&stream).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (EPISODE_DURATIONS[0], true))
        .await;
}

/// An unrelated hint queued while the read that finds Kitchen stopped at the end is held:
/// the Finished write it leaves due at once is still made at once, though the hint is
/// reconciled first, and time doesn't move for it.
#[tokio::test]
async fn a_hint_does_not_displace_the_first_finished_write() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    let stream = setup.household.fetched(&setup.kitchen).await.uri;
    eventually("leases never established", WITHIN, async || {
        setup.household.subscriptions().len() == 4
    })
    .await;
    setup.household.drop_notifications(true);
    setup.advance(590).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (590.0, false))
        .await;
    setup.advance_and_settle(5).await;
    setup.read_every_second(4).await;
    setup.settle().await;
    let writes = proxy.progress_writes();
    let mut held = setup
        .household
        .hold_next_call(&setup.kitchen, "GetPositionInfo");
    setup.advance(1).await;
    held.arrived().await;
    setup.hint(1).await;
    held.release();
    setup
        .wait_for_progress(&setup.alice, &episode, (EPISODE_DURATIONS[0], true))
        .await;
    setup.wait_until_no_handoff().await;
    assert_gone(&stream).await;
    assert_eq!(proxy.progress_writes(), writes + 1);
}

/// As above, but Kitchen can't tell what it plays when the hint reads it, and stays so for
/// 10 seconds: the first Finished write, not made, waits for the next tick instead of asking
/// Alice's key and reading Kitchen every second. Readable again, it is written there.
#[tokio::test]
async fn an_unreadable_group_after_the_end_is_not_read_every_second_for_the_finished_write() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    let stream = setup.household.fetched(&setup.kitchen).await.uri;
    eventually("leases never established", WITHIN, async || {
        setup.household.subscriptions().len() == 4
    })
    .await;
    setup.household.drop_notifications(true);
    setup.advance(590).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (590.0, false))
        .await;
    setup.advance_and_settle(5).await;
    setup.read_every_second(4).await;
    setup.settle().await;
    let writes = proxy.progress_writes();
    let mut held = setup
        .household
        .hold_next_call(&setup.kitchen, "GetPositionInfo");
    setup.advance(1).await;
    held.arrived().await;
    let mut identity = proxy.hold_next_identity_answer();
    setup.hint(1).await;
    held.release();
    identity.answered().await;
    setup
        .household
        .set_fault(&setup.kitchen, Fault::FailTransportInfo);
    let reads = || setup.asked(READ) + setup.asked(READ_POSITION);
    let before = reads();
    identity.release();
    eventually("Kitchen was never read for the hint", WITHIN, async || {
        reads() > before
    })
    .await;
    setup.settle().await;
    let before = (proxy.identity_requests(), reads());
    for _ in 0..10 {
        setup.advance(1).await;
        setup.settle().await;
    }
    assert!(
        proxy.identity_requests() <= before.0 + 1,
        "Alice's key asked {} times in 10 seconds",
        proxy.identity_requests() - before.0
    );
    assert!(
        reads() <= before.1 + 2,
        "Kitchen read {} times in 10 seconds",
        reads() - before.1
    );
    assert_eq!(setup.handoffs().await, 1);
    assert_eq!(proxy.progress_writes(), writes);
    setup.household.set_fault(&setup.kitchen, Fault::None);
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (EPISODE_DURATIONS[0], true))
        .await;
    setup.wait_until_no_handoff().await;
    assert_gone(&stream).await;
    assert_eq!(proxy.progress_writes(), writes + 1);
}

/// A Finished write failed at the end (a Library Server outage); a hint finds Radio, and
/// while Alice's key is checked Kitchen is back, stopped, on the old stream. The check made
/// for the source spends no Finished retry; the retry at the next tick still lands.
#[tokio::test]
async fn a_hint_with_a_restored_stopped_stream_spends_no_finished_retry() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let leases = async || setup.household.subscriptions().len() == 4;
    eventually("Kitchen and Office never subscribed", WITHIN, leases).await;
    setup.household.drop_notifications(true);
    setup.ended_with_finished_failing(&proxy, usize::MAX).await;
    let stream = setup.household.uri(&setup.kitchen).unwrap();
    let mut identity = proxy.hold_next_identity_answer();
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.hint(1).await;
    identity.answered().await;
    let reads = setup.asked(READ_POSITION);
    let track = FakeTrack {
        uri: stream.clone(),
        ..FakeTrack::new("Old stream", Duration::from_secs(3600))
    };
    setup.household.play(&setup.kitchen, track);
    setup.household.stop(&setup.kitchen);
    identity.release();
    eventually("Kitchen was never read again", WITHIN, async || {
        setup.asked(READ_POSITION) > reads
    })
    .await;
    setup.settle().await;
    assert_eq!(
        proxy.progress_writes_failed(),
        1,
        "the source's key check spent a Finished retry"
    );
    assert_eq!(setup.handoffs().await, 1);
    proxy.fail_progress_writes(0);
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (EPISODE_DURATIONS[0], true))
        .await;
    setup.wait_until_no_handoff().await;
}

/// With a Finished write pending and Kitchen telling no source at all, Alice's key is still
/// checked at the next tick, notifications suppressed: deleted, the Handoff is removed
/// without another write.
#[tokio::test]
async fn a_key_revoked_while_a_finished_write_waits_on_no_source_ends_the_handoff() {
    let (proxy, setup) = setup_with_proxy().await;
    setup.household.drop_notifications(true);
    setup.ended_with_finished_failing(&proxy, 1).await;
    let stream = setup.household.uri(&setup.kitchen).unwrap();
    let mut cleared = FakeTrack::new("Cleared queue", Duration::from_secs(3600));
    cleared.uri.clear();
    setup.household.play(&setup.kitchen, cleared);
    let writes = proxy.progress_writes();
    setup.abs.delete_api_key(&setup.alice.api_key).await;
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&stream).await;
    assert_eq!(proxy.progress_writes(), writes);
    assert_eq!(
        setup.bridge.api().current_user_error(&setup.alices).await,
        SESSION_INVALID
    );
}

/// Alice's Handoff of episode 0 played to its end and Finished was written, but ending it in
/// the store fails (the database locked): a settled Finished. Returns the old stream's URL and
/// the lock, still held.
async fn finished_whose_end_fails(setup: &mut Setup) -> (String, rusqlite::Connection) {
    let episode = setup.episode(0);
    setup.household.drop_notifications(true);
    setup
        .start(&setup.alices, &episode, Some(EPISODE_DURATIONS[0]))
        .await;
    let old_stream = setup.household.fetched(&setup.kitchen).await.uri;
    setup.advance(590).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (590.0, false))
        .await;
    setup.advance_and_read(5).await;
    let lock = rusqlite::Connection::open(setup.bridge.database_path()).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE;").unwrap();
    setup.read_every_second(5).await;
    setup
        .wait_for_progress(&setup.alice, &episode, (EPISODE_DURATIONS[0], true))
        .await;
    // Finished may land with its answer too late for the Bridge: then it is tried again at
    // the next tick, at most `FINISH_TRIES` (3) times, and the end is stored after the last.
    // A retry's key check may go unanswered while this test waits on the log.
    for tries in 1.. {
        let unlanded = std::cell::Cell::new(false);
        setup.bridge.wait_for_event(|event| {
            let try_failed = event["cause"] == "end of Item"
                && event["finished"] == true
                && (event["message"] == "Progress write not confirmed"
                    || event["message"] == "Progress not written");
            unlanded.set(try_failed);
            try_failed
                || (event["message"] == "storage failed"
                    && event["operation"] == "end a Handoff played to its end")
        });
        if !unlanded.get() {
            break;
        }
        assert!(tries <= 3, "Finished was tried more than 3 times");
        if tries < 3 {
            setup.advance(30).await;
        }
    }
    assert_eq!(setup.handoffs().await, 1);
    assert!(serves(&old_stream).await);
    (old_stream, lock)
}

#[tokio::test]
async fn takeover_after_a_failed_natural_end_writes_no_progress_again() {
    let (proxy, mut setup) = setup_with_proxy().await;
    let (old_stream, lock) = finished_whose_end_fails(&mut setup).await;
    let writes = proxy.progress_writes();
    setup.household.play(
        &setup.kitchen,
        FakeTrack::new("Radio", Duration::from_secs(3600)),
    );
    setup.hint(1).await;
    setup.bridge.wait_for_event(|event| {
        event["message"] == "storage failed" && event["operation"] == "end a Handoff on Takeover"
    });
    lock.execute_batch("ROLLBACK;").unwrap();
    setup.advance(30).await;
    setup.wait_until_no_handoff().await;
    assert_gone(&old_stream).await;
    assert_eq!(
        proxy.progress_writes(),
        writes,
        "Takeover wrote Progress again"
    );
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((EPISODE_DURATIONS[0], true))
    );
}

#[tokio::test]
async fn a_replacement_after_a_failed_natural_end_writes_no_progress_again() {
    let (proxy, mut setup) = setup_with_proxy().await;
    let (old_stream, lock) = finished_whose_end_fails(&mut setup).await;
    lock.execute_batch("ROLLBACK;").unwrap();
    let writes = proxy.progress_writes();
    setup.start(&setup.bobs, &setup.episode(1), None).await;
    assert_bobs_handoff_listed(&setup).await;
    assert_gone(&old_stream).await;
    assert_eq!(
        proxy.progress_writes(),
        writes,
        "the replacement wrote Progress again"
    );
    assert_eq!(
        setup.progress(&setup.alice, &setup.episode(0)).await,
        Some((EPISODE_DURATIONS[0], true))
    );
    setup.advance(30).await;
    setup
        .wait_for_progress(&setup.bob, &setup.episode(1), (30.0, false))
        .await;
    assert_bobs_handoff_listed(&setup).await;
}

/// A start whose healthy topology read holds no Group (every player telling an empty one) is
/// refused as not found before it waits for the turn, and leaves Alice's active Handoff as it
/// was: no playback command, no final Progress for it, the same Handoff listed and its stream
/// still served.
#[tokio::test]
async fn a_start_finding_no_group_keeps_the_active_handoff() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(true);
    let listed = setup.bridge.api().handoffs(&setup.bobs).await;
    assert_eq!(listed.len(), 1);
    let writes = proxy.progress_writes();
    let sent = setup.household.actions_of(&setup.kitchen).len();
    setup
        .household
        .set_fault(&setup.kitchen, Fault::EmptyTopology);
    setup
        .household
        .set_fault(&setup.office, Fault::EmptyTopology);
    let refused = setup
        .bridge
        .api()
        .start_handoff_error(&setup.bobs, &setup.episode(1), setup.kitchen.uuid())
        .await;
    assert_eq!(
        refused,
        (reqwest::StatusCode::NOT_FOUND, api::ApiError::GroupNotFound)
    );
    let calls = setup.household.actions_of(&setup.kitchen);
    assert!(
        calls[sent..]
            .iter()
            .all(|action| action == "ZoneGroupTopology#GetZoneGroupState"),
        "the refused start called Kitchen: {:?}",
        &calls[sent..]
    );
    setup.household.set_fault(&setup.kitchen, Fault::None);
    setup.household.set_fault(&setup.office, Fault::None);
    assert_eq!(setup.bridge.api().handoffs(&setup.bobs).await, listed);
    assert!(serves(&stream).await);
    assert_eq!(proxy.progress_writes(), writes);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((11.0, false))
    );
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
}

/// A start whose topology read fails before it waits for the turn (every player answering
/// garbage) is refused, and leaves Alice's active Handoff as it was: no playback command, no
/// final Progress for it, the same Handoff listed and its stream still served.
#[tokio::test]
async fn a_start_whose_topology_read_fails_keeps_the_active_handoff() {
    let (proxy, setup) = setup_with_proxy().await;
    let episode = setup.episode(0);
    let stream = alice_playing(&setup, 30).await;
    setup
        .set_progress(&setup.alice, &episode, 11.0, false)
        .await;
    setup.household.drop_notifications(true);
    let listed = setup.bridge.api().handoffs(&setup.bobs).await;
    let writes = proxy.progress_writes();
    let sent = setup.household.actions_of(&setup.kitchen).len();
    setup.household.set_fault(&setup.kitchen, Fault::Garbage);
    setup.household.set_fault(&setup.office, Fault::Garbage);
    let refused = setup
        .bridge
        .api()
        .start_handoff_error(&setup.bobs, &setup.episode(1), setup.kitchen.uuid())
        .await;
    assert_eq!(refused, SONOS_UNREACHABLE);
    let calls = setup.household.actions_of(&setup.kitchen);
    assert!(
        calls[sent..]
            .iter()
            .all(|action| action == "ZoneGroupTopology#GetZoneGroupState"),
        "the refused start called Kitchen: {:?}",
        &calls[sent..]
    );
    setup.household.set_fault(&setup.kitchen, Fault::None);
    setup.household.set_fault(&setup.office, Fault::None);
    assert_eq!(setup.bridge.api().handoffs(&setup.bobs).await, listed);
    assert!(serves(&stream).await);
    assert_eq!(proxy.progress_writes(), writes);
    assert_eq!(
        setup.progress(&setup.alice, &episode).await,
        Some((11.0, false))
    );
    assert_eq!(setup.household.transport_state(&setup.kitchen), "PLAYING");
}

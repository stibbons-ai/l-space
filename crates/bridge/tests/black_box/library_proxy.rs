//! An HTTP proxy on loopback in front of a Library Server that, once told to, answers some
//! requests itself instead of passing them on:
//!
//! - [`LibraryProxy::hide_lengths`]: every Item lookup (`GET /api/items/<id>`, exactly one path
//!   segment after `/api/items/`, any query) with each `duration` in it set to `null`: an Item
//!   whose length Audiobookshelf doesn't know (as for an audio file it could not probe),
//!   without seeding one.
//! - [`LibraryProxy::reject_item_lookups`]: every Item lookup at once with 401, as for a
//!   rejected key.
//! - [`LibraryProxy::hang_identity`]: every `GET /api/me` never.
//! - [`LibraryProxy::delay_next_identity`]: the next `GET /api/me` only after a while, as a
//!   slow Library Server would.
//! - [`LibraryProxy::hold_next_identity`]: the next `GET /api/me` until the test releases it.
//! - [`LibraryProxy::hold_next_identity_answer`], [`LibraryProxy::hold_next_item_answer`]: the
//!   next `GET /api/me`'s or Item lookup's answer, once the Library Server gave it, until the
//!   test releases it.
//! - [`LibraryProxy::reject_progress_writes`]: every `PATCH /api/me/progress/...` at once with
//!   401, as for a rejected key, while the key stays valid, until
//!   [`LibraryProxy::pass_progress_writes`].
//! - [`LibraryProxy::fail_progress_writes`]: the next few of them with 500, as a Library
//!   Server failing for a moment would.
//! - [`LibraryProxy::delay_progress_writes`]: every one of them only after a while, as a slow
//!   Library Server would.
//! - [`LibraryProxy::hold_next_progress_write`]: the next one until the test releases it.
//! - [`LibraryProxy::name_files_ogg`]: every Item lookup with each file name in it ending in
//!   `.ogg`: an Item in a format Sonos plays and the iPhone doesn't, without seeding one.
//!
//! Everything else, also every deeper path under an Item (its files, its cover), passes as it
//! is. [`LibraryProxy::progress_writes`] counts the Progress writes that arrived, whatever
//! the proxy answered them, and [`LibraryProxy::identity_requests`] every `GET /api/me`.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use test_support::WITHIN;

/// The most of a body the proxy passes on.
const MAX_BODY: usize = 64 << 20;

/// Proxies requests on its own port to a Library Server; stops when dropped.
pub struct LibraryProxy {
    port: u16,
    faults: Arc<Faults>,
    serving: JoinHandle<()>,
}

/// What the proxy answers itself; none at first.
#[derive(Default)]
struct Faults {
    hide_lengths: AtomicBool,
    reject_item_lookups: AtomicBool,
    hang_identity: AtomicBool,
    reject_progress_writes: AtomicBool,
    name_files_ogg: AtomicBool,
    /// How many Progress writes arrived so far.
    progress_writes: AtomicUsize,
    /// How many Progress writes are still to fail.
    fail_progress_writes: AtomicUsize,
    /// How many failed so far.
    progress_writes_failed: AtomicUsize,
    /// How long, in milliseconds, each Progress write is held before it is passed on.
    progress_write_delay_ms: AtomicU64,
    /// How many `GET /api/me` arrived so far.
    identity_requests: AtomicUsize,
    /// How long, in milliseconds, the next `GET /api/me` is held before it is passed on.
    next_identity_delay_ms: AtomicU64,
    /// What the next Progress write waits for before it is passed on, if anything.
    next_write_held: Mutex<Option<Held>>,
    /// What the next `GET /api/me` waits for before it is passed on, if anything.
    next_identity_held: Mutex<Option<Held>>,
    /// What the next `GET /api/me`'s answer waits for before it is passed back, if anything.
    next_identity_answer_held: Mutex<Option<Held>>,
    /// What the next Item lookup's answer waits for before it is passed back, if anything.
    next_item_answer_held: Mutex<Option<Held>>,
}

#[derive(Clone)]
struct Proxy {
    target: String,
    faults: Arc<Faults>,
    http: reqwest::Client,
}

impl LibraryProxy {
    /// Starts proxying a free loopback port to `target`, a base URL; answers nothing itself yet.
    pub async fn to(target: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind Library Server proxy");
        let port = listener.local_addr().expect("proxy address").port();
        let faults = Arc::new(Faults::default());
        let proxy = Proxy {
            target: target.trim_end_matches('/').to_owned(),
            faults: Arc::clone(&faults),
            http: reqwest::Client::new(),
        };
        let router = Router::new().fallback(forward).with_state(proxy);
        let serving = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("Library Server proxy");
        });
        Self {
            port,
            faults,
            serving,
        }
    }

    /// The proxy's URL, as an operator would configure it.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// From now on, Item lookups tell no length.
    pub fn hide_lengths(&self) {
        self.faults.hide_lengths.store(true, Ordering::SeqCst);
    }

    /// From now on, Item lookups are rejected with 401 at once.
    pub fn reject_item_lookups(&self) {
        self.faults
            .reject_item_lookups
            .store(true, Ordering::SeqCst);
    }

    /// From now on, `GET /api/me` is never answered.
    pub fn hang_identity(&self) {
        self.faults.hang_identity.store(true, Ordering::SeqCst);
    }

    /// The next `GET /api/me` is passed on only after `delay`, in real time; later ones at once.
    pub fn delay_next_identity(&self, delay: Duration) {
        let millis = u64::try_from(delay.as_millis()).expect("a delay in milliseconds");
        self.faults
            .next_identity_delay_ms
            .store(millis, Ordering::SeqCst);
    }

    /// The next `GET /api/me` is held when it arrives, and passed on only once the returned
    /// [`HeldRequest`] is released (or dropped).
    pub fn hold_next_identity(&self) -> HeldRequest {
        hold(&self.faults.next_identity_held)
    }

    /// The next `GET /api/me` is passed on as ever, and its answer held once the Library
    /// Server gave it, until the returned [`HeldAnswer`] is released (or dropped).
    pub fn hold_next_identity_answer(&self) -> HeldAnswer {
        hold_answer(&self.faults.next_identity_answer_held)
    }

    /// As [`Self::hold_next_identity_answer`], for the next Item lookup.
    pub fn hold_next_item_answer(&self) -> HeldAnswer {
        hold_answer(&self.faults.next_item_answer_held)
    }

    /// From now on, Progress writes are rejected with 401 at once.
    pub fn reject_progress_writes(&self) {
        self.faults
            .reject_progress_writes
            .store(true, Ordering::SeqCst);
    }

    /// From now on, Item lookups name every file as an Ogg file.
    pub fn name_files_ogg(&self) {
        self.faults.name_files_ogg.store(true, Ordering::SeqCst);
    }
    /// From now on, Progress writes pass again.
    pub fn pass_progress_writes(&self) {
        self.faults
            .reject_progress_writes
            .store(false, Ordering::SeqCst);
    }

    /// The next `times` Progress writes fail with 500, without reaching the Library Server.
    pub fn fail_progress_writes(&self, times: usize) {
        self.faults
            .fail_progress_writes
            .store(times, Ordering::SeqCst);
    }

    /// How many Progress writes failed with 500 so far ([`Self::fail_progress_writes`]).
    pub fn progress_writes_failed(&self) -> usize {
        self.faults.progress_writes_failed.load(Ordering::SeqCst)
    }

    /// How many Progress writes arrived so far, answered by the proxy or passed on.
    pub fn progress_writes(&self) -> usize {
        self.faults.progress_writes.load(Ordering::SeqCst)
    }

    /// How many `GET /api/me` (whom a key acts for) arrived so far, answered or not.
    pub fn identity_requests(&self) -> usize {
        self.faults.identity_requests.load(Ordering::SeqCst)
    }

    /// From now on, each Progress write is passed on only after `delay`, in real time.
    pub fn delay_progress_writes(&self, delay: Duration) {
        let millis = u64::try_from(delay.as_millis()).expect("a delay in milliseconds");
        self.faults
            .progress_write_delay_ms
            .store(millis, Ordering::SeqCst);
    }

    /// The next Progress write is held when it arrives, and passed on only once the returned
    /// [`HeldRequest`] is released (or dropped).
    pub fn hold_next_progress_write(&self) -> HeldRequest {
        hold(&self.faults.next_write_held)
    }
}

/// Arms `slot` to hold the next request it is for.
fn hold(slot: &Mutex<Option<Held>>) -> HeldRequest {
    let (release, held) = oneshot::channel();
    let (answered, answer) = oneshot::channel();
    *slot.lock().expect("held request") = Some(Held { held, answered });
    HeldRequest { release, answer }
}

/// Arms `slot` to hold the answer to the next request it is for.
fn hold_answer(slot: &Mutex<Option<Held>>) -> HeldAnswer {
    let HeldRequest { release, answer } = hold(slot);
    HeldAnswer { release, answer }
}

/// Waits, if `slot` is armed, until its held request is released (or dropped); returns what
/// to tell once the Library Server answered it.
async fn pass_held(slot: &Mutex<Option<Held>>) -> Option<oneshot::Sender<()>> {
    let held = slot.lock().expect("held request").take()?;
    // Released or dropped, it passes on.
    let _ = held.held.await;
    Some(held.answered)
}

/// Lets a held Progress write or identity request pass
/// ([`LibraryProxy::hold_next_progress_write`], [`LibraryProxy::hold_next_identity`]).
pub struct HeldRequest {
    release: oneshot::Sender<()>,
    answer: oneshot::Receiver<()>,
}

impl HeldRequest {
    /// Passes the held request on, and waits until the Library Server answered it. Panics if
    /// none was answered within [`WITHIN`]: none was held (none arrived, or one failed or
    /// rejected by the proxy answered first); or at once if the held request was taken but
    /// dropped unanswered (the proxy's task for it panicked on the upstream call).
    pub async fn release(self) {
        self.release
            .send(())
            .expect("the held request is still waiting");
        tokio::time::timeout(WITHIN, self.answer)
            .await
            .expect("no held request was answered: none arrived to be held")
            .expect("the held request was dropped unanswered");
    }
}

/// Lets a Library Server answer held by the proxy go back
/// ([`LibraryProxy::hold_next_identity_answer`], [`LibraryProxy::hold_next_item_answer`]).
pub struct HeldAnswer {
    release: oneshot::Sender<()>,
    answer: oneshot::Receiver<()>,
}

impl HeldAnswer {
    /// Waits until the Library Server answered the request, now held. Panics if none was
    /// answered within [`WITHIN`].
    pub async fn answered(&mut self) {
        tokio::time::timeout(WITHIN, &mut self.answer)
            .await
            .expect("no request was answered: none arrived to be held")
            .expect("the held request was dropped unanswered");
    }

    /// Passes the held answer back.
    pub fn release(self) {
        let _ = self.release.send(());
    }
}

/// A held request's side of a [`HeldRequest`].
struct Held {
    held: oneshot::Receiver<()>,
    answered: oneshot::Sender<()>,
}

impl Drop for LibraryProxy {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

async fn forward(State(proxy): State<Proxy>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let faults = &proxy.faults;
    let path = parts
        .uri
        .path_and_query()
        .map_or("/", |path| path.as_str())
        .to_owned();
    let item_lookup = parts.method == Method::GET
        && parts
            .uri
            .path()
            .strip_prefix("/api/items/")
            .is_some_and(|id| !id.is_empty() && !id.contains('/'));
    let progress_write =
        parts.method == Method::PATCH && parts.uri.path().starts_with("/api/me/progress/");
    if progress_write {
        faults.progress_writes.fetch_add(1, Ordering::SeqCst);
    }
    let rejected = (item_lookup && faults.reject_item_lookups.load(Ordering::SeqCst))
        || (progress_write && faults.reject_progress_writes.load(Ordering::SeqCst));
    if rejected {
        let response = Response::builder().status(StatusCode::UNAUTHORIZED);
        return response.body(Body::empty()).expect("response");
    }
    let failing = |left: usize| left.checked_sub(1);
    if progress_write
        && faults
            .fail_progress_writes
            .try_update(Ordering::SeqCst, Ordering::SeqCst, failing)
            .is_ok()
    {
        faults.progress_writes_failed.fetch_add(1, Ordering::SeqCst);
        let response = Response::builder().status(StatusCode::INTERNAL_SERVER_ERROR);
        return response.body(Body::empty()).expect("response");
    }
    let mut held_answer = if item_lookup {
        faults
            .next_item_answer_held
            .lock()
            .expect("held answer")
            .take()
    } else {
        None
    };
    let mut answered = None;
    if progress_write {
        answered = pass_held(&faults.next_write_held).await;
        let delay = faults.progress_write_delay_ms.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    if parts.method == Method::GET && parts.uri.path() == "/api/me" {
        faults.identity_requests.fetch_add(1, Ordering::SeqCst);
        held_answer = faults
            .next_identity_answer_held
            .lock()
            .expect("held answer")
            .take();
        if faults.hang_identity.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        answered = pass_held(&faults.next_identity_held).await;
        let delay = faults.next_identity_delay_ms.swap(0, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let hidden = item_lookup && faults.hide_lengths.load(Ordering::SeqCst);
    let ogg = item_lookup && faults.name_files_ogg.load(Ordering::SeqCst);
    let body = to_bytes(body, MAX_BODY).await.expect("request body");
    let mut sent = proxy
        .http
        .request(parts.method, format!("{}{path}", proxy.target))
        .body(body);
    for (name, value) in &parts.headers {
        if ![
            header::HOST,
            header::CONTENT_LENGTH,
            header::CONNECTION,
            header::ACCEPT_ENCODING,
        ]
        .contains(name)
        {
            sent = sent.header(name, value);
        }
    }
    let answer = sent.send().await.expect("Library Server answers");
    let status = answer.status();
    let headers = answer.headers().clone();
    let mut bytes = answer.bytes().await.expect("answer body").to_vec();
    if let Some(answered) = answered {
        // Dropped by now if the test no longer waits for it.
        let _ = answered.send(());
    }
    if let Some(Held { held, answered }) = held_answer {
        let _ = answered.send(());
        // Released or dropped, it goes back.
        let _ = held.await;
    }
    if (hidden || ogg) && status.is_success() {
        let mut json: serde_json::Value = serde_json::from_slice(&bytes).expect("Item JSON");
        if hidden {
            hide_durations(&mut json);
        }
        if ogg {
            name_ogg(&mut json);
        }
        bytes = serde_json::to_vec(&json).expect("Item JSON");
    }
    let mut response = Response::builder().status(status);
    for (name, value) in &headers {
        if ![
            header::CONTENT_LENGTH,
            header::TRANSFER_ENCODING,
            header::CONNECTION,
        ]
        .contains(name)
        {
            response = response.header(name, value);
        }
    }
    response.body(Body::from(bytes)).expect("response")
}

/// Sets every `duration` in `json` to `null`.
fn hide_durations(json: &mut serde_json::Value) {
    match json {
        serde_json::Value::Object(object) => {
            if let Some(duration) = object.get_mut("duration") {
                *duration = serde_json::Value::Null;
            }
            object.values_mut().for_each(hide_durations);
        }
        serde_json::Value::Array(array) => array.iter_mut().for_each(hide_durations),
        _ => {}
    }
}

/// Has every `filename` in `json` end in `.ogg` instead of its own extension.
fn name_ogg(json: &mut serde_json::Value) {
    match json {
        serde_json::Value::Object(object) => {
            if let Some(serde_json::Value::String(name)) = object.get_mut("filename") {
                let stem = name
                    .rsplit_once('.')
                    .map_or(name.as_str(), |(stem, _)| stem);
                *name = format!("{stem}.ogg");
            }
            object.values_mut().for_each(name_ogg);
        }
        serde_json::Value::Array(array) => array.iter_mut().for_each(name_ogg),
        _ => {}
    }
}

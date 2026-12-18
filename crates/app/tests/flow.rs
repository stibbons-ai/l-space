//! The App's flow against a real Bridge and a real Audiobookshelf (PRD "Testing Decisions"):
//! each test drives [`App`] as the UI does and observes through it, the device storage it
//! leaves behind (by launching the App again on it), and the Bridge's App API.
//!
//! The App's server function client is process-wide, so tests take turns ([`run`]), and every
//! launch starts from a cold client ([`Device::launch`]). The Bridge binary must be built first
//! (`cargo build -p bridge`; `mise run test` does).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use api::{
    ApiError, ApiKey, EpisodeFilter, Group, GroupMember, Home, HomeEntry, Item, ItemId, Library,
    LibraryEntry, LibraryKind, LibraryServer, NowPlaying, Podcast, Progress, Session, Skip,
    TransportState,
};
use app::flow::{App, Notice, Screen};
use app::i18n::{self, Language, LanguageChoice, Text};
use app::local::{LocalPlayer, LocalSkip, LocalStatus, Media, PlayerEvent, REPORT_EVERY, Speed};
use app::storage::{DeviceStore, FileStore, LoadError, Stored, StoredSession};
use clock::{Clock, ManualClock};
use sonos_fake::{FakeTrack, Fault, Household, PlayerId};
use tempfile::TempDir;
use test_support::audiobookshelf::{AbsUser, Audiobookshelf, EPISODE_PUBLISHED_AT};
use test_support::bridge::{
    TestBridge, acting_on, home_episode, home_long_book, home_with_sonos_toml, library_server_toml,
    named_library_server_toml,
};
use test_support::closed_port;
use tokio::sync::mpsc;

/// The seeded audiobook Library.
fn audiobooks(abs: &Audiobookshelf) -> Library {
    Library {
        id: abs.seeded().audiobook_library.clone(),
        name: "Audiobooks".into(),
        kind: LibraryKind::Audiobooks,
    }
}

/// The seeded podcast Library.
fn podcasts(abs: &Audiobookshelf) -> Library {
    Library {
        id: abs.seeded().podcast_library.clone(),
        name: "Podcasts".into(),
        kind: LibraryKind::Podcasts,
    }
}

/// The Libraries screen listing every seeded Library.
fn libraries(abs: &Audiobookshelf) -> Screen {
    Screen::Libraries {
        libraries: vec![audiobooks(abs), podcasts(abs)],
        notice: None,
    }
}

/// Home as a new user who sees only `library` finds it, with `notice`: nothing in progress,
/// and the podcast's episodes, newest first, if they see the podcasts.
fn home_seeing(abs: &Audiobookshelf, library: Library, notice: Option<Notice>) -> Screen {
    let latest_episodes = match library.kind {
        LibraryKind::Podcasts => (0..3).rev().map(|n| home_episode(abs, n, None)).collect(),
        LibraryKind::Audiobooks => Vec::new(),
    };
    Screen::Home {
        home: Some(Home {
            continue_listening: Vec::new(),
            latest_episodes,
        }),
        notice,
    }
}

/// Home as a new user who sees every seeded Library finds it, with `notice`: where a login
/// lands.
fn fresh_home(abs: &Audiobookshelf, notice: Option<Notice>) -> Screen {
    home_seeing(abs, podcasts(abs), notice)
}

/// Panics unless `app` shows Home without a notice.
fn assert_on_home(app: &App) {
    assert!(
        matches!(app.screen(), Screen::Home { notice: None, .. }),
        "{:?}",
        app.screen()
    );
}

/// One runtime for every test, as the App has one: the client's connection pool belongs to it.
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime")
});

static TURN: Mutex<()> = Mutex::new(());

/// Runs `test` on the shared runtime while no other test runs.
fn run(test: impl AsyncFnOnce()) {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    RUNTIME.block_on(test());
}

/// Short, so tests against something that never answers stay fast. Only those tests use it:
/// real calls through the Bridge to Audiobookshelf get the App's default.
const SHORT_CALL_TIMEOUT: Duration = Duration::from_millis(500);

/// The App's device storage, kept across launches. Saves fail while `fail_saves` is set.
#[derive(Debug, Clone)]
struct Device {
    dir: Arc<TempDir>,
    locale: &'static str,
    fail_saves: Arc<AtomicBool>,
}

impl Device {
    fn new() -> Self {
        Self::with_locale("en-US")
    }

    fn with_locale(locale: &'static str) -> Self {
        Self {
            dir: Arc::new(TempDir::new().expect("temp dir")),
            locale,
            fail_saves: Arc::default(),
        }
    }

    fn file(&self) -> FileStore {
        FileStore::new(self.path())
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("app.json")
    }

    /// The files in the device's App directory.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Launches the App on this device, as a fresh process would, and waits for its first
    /// screen.
    async fn launch(&self) -> App {
        self.launch_with(None).await
    }

    /// [`Device::launch`] with Bridge calls bounded by [`SHORT_CALL_TIMEOUT`].
    async fn launch_impatient(&self) -> App {
        self.launch_with(Some(SHORT_CALL_TIMEOUT)).await
    }

    async fn launch_with(&self, call_timeout: Option<Duration>) -> App {
        // A fresh process has no server URL and no `Authorization` header yet.
        dioxus::fullstack::set_server_url("");
        dioxus::fullstack::clear_request_headers();
        let mut app = App::open(Arc::new(self.clone()), Some(self.locale));
        if let Some(timeout) = call_timeout {
            app = app.with_call_timeout(timeout);
        }
        app.start().await;
        app
    }

    /// Changes what the device holds, as a previous App version or a disk error might.
    fn edit(&self, change: impl FnOnce(&mut serde_json::Value)) {
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(self.path()).expect("app.json")).unwrap();
        change(&mut json);
        std::fs::write(self.path(), json.to_string()).unwrap();
    }
}

impl DeviceStore for Device {
    fn load(&self) -> Result<Stored, LoadError> {
        self.file().load()
    }

    fn save(&self, stored: &Stored) -> io::Result<()> {
        if self.fail_saves.load(Ordering::SeqCst) {
            return Err(io::Error::other("disk full"));
        }
        self.file().save(stored)
    }
}

/// The configuration naming the shared Audiobookshelf `abs` as the Library Server "Home",
/// followed by `unreachable`.
fn home_config(abs: &Audiobookshelf, unreachable: &str) -> String {
    format!(
        "{}{}",
        named_library_server_toml(abs.base_url(), "Home"),
        library_server_toml(unreachable),
    )
}

/// A Bridge with the shared Audiobookshelf as its Library Server "Home", followed by one
/// nothing answers for.
fn bridge_with_abs() -> (TestBridge, Arc<Audiobookshelf>, String) {
    let abs = Audiobookshelf::shared();
    let unreachable = format!("http://{}", closed_port());
    let bridge = TestBridge::start(&home_config(&abs, &unreachable));
    (bridge, abs, unreachable)
}

/// A Bridge with the shared Audiobookshelf as its Library Server "Home", searching `household`
/// for Sonos players.
fn bridge_with_household(household: &Household) -> (TestBridge, Arc<Audiobookshelf>) {
    let abs = Audiobookshelf::shared();
    let config = home_with_sonos_toml(abs.base_url(), household.ssdp());
    (TestBridge::start(&config), abs)
}

/// Restarts `bridge` on `config` and points `device` at it: it may listen on another port.
fn restart_bridge(bridge: &mut TestBridge, device: &Device, config: &str) {
    bridge.restart_with(config);
    device.edit(|json| json["bridge_url"] = bridge.url().into());
}

/// Launches the App on `device`, enters `bridge`'s URL and logs in as `user` on `abs`.
async fn logged_in(
    device: &Device,
    bridge: &TestBridge,
    abs: &Audiobookshelf,
    user: &AbsUser,
) -> App {
    let app = logged_in_behind(device, bridge, abs.base_url(), user).await;
    assert_on_home(&app);
    app
}

/// Launches the App on `device`, enters `bridge`'s URL and logs in as `user` on the Library
/// Server at `library_server`, whatever the login shows.
async fn logged_in_behind(
    device: &Device,
    bridge: &TestBridge,
    library_server: &str,
    user: &AbsUser,
) -> App {
    let mut app = device.launch().await;
    app.submit_bridge_url(bridge.url()).await;
    app.log_in(library_server, ApiKey::new(&user.api_key.key))
        .await;
    app
}

/// The selected session the App holds, to check it with the Bridge.
fn session(app: &App) -> Session {
    as_session(app.session().expect("logged in"))
}

/// `stored` as the Bridge's App API takes it.
fn as_session(stored: &StoredSession) -> Session {
    Session {
        token: stored.token.clone(),
        user: stored.user.clone(),
    }
}

/// The notice on screen, as the person reads it.
fn notice_text(app: &App) -> String {
    let notice = app.screen().notice().expect("a notice on screen");
    notice.text(app.language())
}

/// The screen's text in English and in German, by `read` from the App.
async fn texts_of<T>(app: &mut App, read: impl Fn(&App) -> T) -> (T, T) {
    let choice = app.language_choice();
    app.set_language(LanguageChoice::English).await;
    let english = read(app);
    app.set_language(LanguageChoice::German).await;
    let german = read(app);
    app.set_language(choice).await;
    (english, german)
}

/// The notice on screen in English and in German.
async fn notice_texts(app: &mut App) -> (String, String) {
    texts_of(app, notice_text).await
}

fn both(text: Text) -> (String, String) {
    (
        i18n::text(Language::English, text),
        i18n::text(Language::German, text),
    )
}

/// A loopback server that accepts connections and never answers.
fn silent_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    addr
}

/// A loopback web server that answers every request with `status` (e.g. `404 Not Found`) and
/// a `content_type` body.
fn web_server(status: &'static str, content_type: &'static str, body: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut request = [0; 4096];
            let _ = stream.read(&mut request);
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{addr}")
}

/// A router's or captive portal's web page.
fn html_page_server() -> String {
    web_server("200 OK", "text/html", "<html><body>Welcome</body></html>")
}

/// What went through a [`proxy`]: each request line, and for each one passed on the status
/// line of the answer.
type ProxyLog = Arc<Mutex<Vec<String>>>;

/// A loopback proxy that passes the first request on to `bridge` and answers every later one
/// with `503 Service Unavailable`, as a reverse proxy does once the Bridge behind it is gone.
fn bridge_then_gone(bridge: &str) -> (String, ProxyLog) {
    let target = bridge
        .strip_prefix("http://")
        .expect("an http:// Bridge URL");
    proxy(target, |index, _| index > 0)
}

/// One HTTP/1.1 request from `stream`, rewritten to close the connection after the response,
/// so the next request comes on a new one.
fn read_request(stream: &TcpStream) -> Vec<u8> {
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        if !lower.starts_with("connection:") {
            head.push_str(&line);
        }
    }
    head.push_str("connection: close\r\n\r\n");
    let mut request = head.into_bytes();
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    request.extend(body);
    request
}

/// What a reverse proxy answers when what is behind it is gone.
const UNAVAILABLE: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

/// What Audiobookshelf answers for something that isn't there.
const NOT_FOUND: &[u8] =
    b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

/// What Audiobookshelf answers for a key it doesn't accept.
const UNAUTHORIZED: &[u8] =
    b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

/// What Audiobookshelf answers for a Library the user may not see.
const FORBIDDEN: &[u8] =
    b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

/// A `200 OK` answer with `body` as JSON, as a proxy hands it out.
fn ok_json(body: &serde_json::Value) -> &'static [u8] {
    let body = body.to_string();
    let answer = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n{body}",
        body.len()
    );
    answer.into_bytes().leak()
}

/// Sends `request` (which closes its connection) to `target` (`host:port`) and returns the
/// whole response.
fn forward(target: &str, request: &[u8]) -> Vec<u8> {
    let mut server = TcpStream::connect(target).unwrap();
    server.write_all(request).unwrap();
    let mut response = Vec::new();
    server.read_to_end(&mut response).unwrap();
    response
}

/// Which requests an [`abs_proxy`] fails: those whose request line starts with this.
type Failing = Arc<Mutex<Option<&'static str>>>;

/// A loopback proxy in front of Audiobookshelf at `abs` (`host:port`) that answers the
/// requests `failing` names with `503 Service Unavailable` and passes every other one on.
fn abs_proxy(abs: &str) -> (String, Failing) {
    let failing = Failing::default();
    let fails = Arc::clone(&failing);
    let (url, _) = proxy(abs, move |_, request| {
        fails
            .lock()
            .unwrap()
            .is_some_and(|prefix| request.starts_with(prefix.as_bytes()))
    });
    (url, failing)
}

/// A loopback proxy in front of `target` (`host:port`): answers the `index`th request with
/// `503 Service Unavailable` when `fails(index, request)`, else passes it on. Logs each
/// request line and, for those passed on, the status line of the answer.
fn proxy(
    target: &str,
    fails: impl Fn(usize, &[u8]) -> bool + Send + Sync + 'static,
) -> (String, ProxyLog) {
    proxy_answering(target, move |index, request| {
        fails(index, request).then_some(UNAVAILABLE)
    })
}

/// A loopback proxy in front of `target` (`host:port`): answers the `index`th request with
/// `answer(index, request)` if that is some, else passes it on. Logs each request line and,
/// for those passed on, the status line of the answer. `answer` may take its time: the request
/// waits for it.
fn proxy_answering(
    target: &str,
    answer: impl Fn(usize, &[u8]) -> Option<&'static [u8]> + Send + Sync + 'static,
) -> (String, ProxyLog) {
    let target = target.to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let log = ProxyLog::default();
    let written = Arc::clone(&log);
    let answer = Arc::new(answer);
    std::thread::spawn(move || {
        for (index, mut stream) in listener.incoming().flatten().enumerate() {
            let (target, written, answer) =
                (target.clone(), Arc::clone(&written), Arc::clone(&answer));
            std::thread::spawn(move || {
                let request = read_request(&stream);
                let record = |bytes: &[u8]| {
                    let line = String::from_utf8_lossy(bytes)
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_owned();
                    written.lock().unwrap().push(line);
                };
                record(&request);
                let response = match answer(index, &request) {
                    Some(answer) => answer.to_vec(),
                    None => {
                        let response = forward(&target, &request);
                        record(&response);
                        response
                    }
                };
                let _ = stream.write_all(&response);
            });
        }
    });
    (format!("http://{addr}"), log)
}

/// How many requests in `log` start with `prefix`.
fn requests(log: &ProxyLog, prefix: &str) -> usize {
    log.lock()
        .unwrap()
        .iter()
        .filter(|line| line.starts_with(prefix))
        .count()
}

/// A Bridge whose Library Server "Home" is the shared Audiobookshelf behind an [`abs_proxy`].
fn bridge_behind_proxy() -> (TestBridge, Arc<Audiobookshelf>, String, Failing) {
    let abs = Audiobookshelf::shared();
    let (proxy, failing) = abs_proxy(abs.address());
    let bridge = TestBridge::start(&named_library_server_toml(&proxy, "Home"));
    (bridge, abs, proxy, failing)
}

/// Fails the test instead of hanging when `action` outlives `limit`.
async fn within<T>(limit: Duration, action: impl Future<Output = T>) -> T {
    tokio::time::timeout(limit, action)
        .await
        .unwrap_or_else(|_| panic!("still waiting after {limit:?}: the call timeout didn't apply"))
}

#[test]
fn the_bridge_url_is_entered_once_and_remembered() {
    let (bridge, abs, unreachable) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let mut app = device.launch().await;
        assert_eq!(app.screen(), &Screen::BridgeUrl { notice: None });

        app.submit_bridge_url("ftp://bridge.local").await;
        assert_eq!(app.screen().notice(), Some(&Notice::BridgeUrlInvalid));

        app.submit_bridge_url(&format!("http://{}", closed_port()))
            .await;
        assert_eq!(
            app.screen(),
            &Screen::BridgeUrl {
                notice: Some(Notice::BridgeUrlUnreachable)
            }
        );
        // Here the address can be changed, so the message says to check it.
        assert_eq!(
            notice_texts(&mut app).await,
            both(Text::ErrorBridgeUrlUnreachable)
        );
        // An address that didn't answer isn't remembered.
        assert_eq!(
            device.launch().await.screen(),
            &Screen::BridgeUrl { notice: None }
        );

        // Without a scheme, as people type it: the App assumes `http://`.
        let typed = bridge.url().strip_prefix("http://").unwrap();
        app.submit_bridge_url(&format!(" {typed}/ ")).await;
        let login = Screen::Login {
            library_servers: vec![
                LibraryServer {
                    base_url: abs.base_url().to_owned(),
                    name: Some("Home".to_owned()),
                },
                LibraryServer {
                    base_url: unreachable.clone(),
                    name: None,
                },
            ],
            notice: None,
        };
        assert_eq!(app.screen(), &login);

        let relaunched = device.launch().await;
        assert_eq!(relaunched.screen(), &login);
        assert_eq!(relaunched.bridge_url(), Some(bridge.url()));
    });
}

#[test]
fn an_address_that_is_not_a_bridge_is_named_as_such_and_not_remembered() {
    let abs = Audiobookshelf::shared();
    let not_found = web_server("404 Not Found", "text/plain", "Not Found");
    let html = html_page_server();
    let device = Device::new();
    run(async || {
        let mut app = device.launch().await;
        for address in [abs.base_url(), &not_found, &html] {
            app.submit_bridge_url(address).await;
            assert_eq!(
                app.screen(),
                &Screen::BridgeUrl {
                    notice: Some(Notice::Api(ApiError::NotABridge))
                },
                "{address}"
            );
            assert_eq!(notice_texts(&mut app).await, both(Text::ErrorNotABridge));
            assert_eq!(device.launch().await.bridge_url(), None, "{address}");
        }

        // A proxy whose Bridge is down.
        for status in [
            "502 Bad Gateway",
            "503 Service Unavailable",
            "504 Gateway Timeout",
        ] {
            let proxy = web_server(status, "text/html", "<h1>proxy</h1>");
            app.submit_bridge_url(&proxy).await;
            assert_eq!(
                app.screen().notice(),
                Some(&Notice::BridgeUrlUnreachable),
                "{status}"
            );
        }
    });
}

/// The redirects a reverse proxy sends, say from `http` to `https`.
const REDIRECTS: [&str; 4] = [
    "301 Moved Permanently",
    "302 Found",
    "307 Temporary Redirect",
    "308 Permanent Redirect",
];

/// An answer redirecting `request` with `status` to its path at `target` (a base URL; empty
/// for the same address), as a reverse proxy does.
fn redirect(status: &str, target: &str, request: &[u8]) -> &'static [u8] {
    let request = String::from_utf8_lossy(request);
    let path = request.split(' ').nth(1).expect("a request line");
    format!(
        "HTTP/1.1 {status}\r\nlocation: {target}{path}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
    )
    .into_bytes()
    .leak()
}

/// A loopback server redirecting every request with `status` to its path at `target`, and the
/// request lines it got.
fn redirecting_to(status: &'static str, target: &str) -> (String, ProxyLog) {
    let target = target.to_owned();
    // Answers every request itself, so nothing is passed on to the upstream.
    proxy_answering("", move |_, request| {
        Some(redirect(status, &target, request))
    })
}

// Loopback TLS with a trusted certificate isn't available (the App trusts only the webpki
// roots), so these redirect from one loopback origin to another (another port), not from
// `http` to `https`: for the App, both are a redirect to another origin.

#[test]
fn an_address_that_redirects_to_a_bridge_is_remembered_as_the_bridges() {
    let (bridge, abs, _) = bridge_with_abs();
    run(async || {
        let user = abs.new_user().await;
        for status in REDIRECTS {
            let (entered, log) = redirecting_to(status, bridge.url());
            let device = Device::new();
            let mut app = device.launch().await;
            app.submit_bridge_url(&entered).await;
            assert!(
                matches!(app.screen(), Screen::Login { notice: None, .. }),
                "{status}: {:?}",
                app.screen()
            );
            assert_eq!(app.bridge_url(), Some(bridge.url()), "{status}");

            // Login is a `POST`, which a 301 or 302 would have turned into a `GET`.
            app.log_in(abs.base_url(), ApiKey::new(&user.api_key.key))
                .await;
            assert_on_home(&app);
            let before = session(&app);
            drop(app);

            let relaunched = device.launch().await;
            assert_on_home(&relaunched);
            assert_eq!(session(&relaunched), before, "{status}");
            assert_eq!(relaunched.bridge_url(), Some(bridge.url()), "{status}");
            // The entered address saw asking for the Library Servers only (the probe, then the
            // `GET` that follows its redirect): no login, no token.
            assert_eq!(
                log.lock().unwrap().as_slice(),
                ["GET /api/library-servers HTTP/1.1"; 2],
                "{status}"
            );
        }
    });
}

#[test]
fn an_address_that_redirects_elsewhere_is_named_as_no_bridge_and_not_remembered() {
    let abs = Audiobookshelf::shared();
    let html = html_page_server();
    let not_found = web_server("404 Not Found", "text/plain", "Not Found");
    let device = Device::with_locale("de-DE");
    run(async || {
        let mut app = device.launch().await;
        for status in REDIRECTS {
            // Empty: back to the same address, a loop.
            for target in [abs.base_url(), &html, &not_found, ""] {
                let (entered, _) = redirecting_to(status, target);
                app.submit_bridge_url(&entered).await;
                assert_eq!(
                    app.screen(),
                    &Screen::BridgeUrl {
                        notice: Some(Notice::Api(ApiError::NotABridge))
                    },
                    "{status} to {target:?}"
                );
                assert_eq!(notice_texts(&mut app).await, both(Text::ErrorNotABridge));
                assert_eq!(device.launch().await.bridge_url(), None, "{status}");
            }
        }
        // A redirect to another page, such as a login, where no Bridge could be.
        let (login_page, _) = proxy_answering("", |_, _| {
            Some(
                b"HTTP/1.1 302 Found\r\nlocation: /login\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
        });
        app.submit_bridge_url(&login_page).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::NotABridge))
        );
        assert_eq!(device.launch().await.bridge_url(), None);
    });
}

#[test]
fn an_address_that_redirects_where_nothing_answers_is_named_as_unreachable_and_not_remembered() {
    let closed = format!("http://{}", closed_port());
    let silent = format!("http://{}", silent_server());
    let device = Device::with_locale("de-DE");
    let limit = SHORT_CALL_TIMEOUT * 10;
    run(async || {
        // Short call timeout: the silent target holds the redirect's `GET` until it applies.
        let mut app = device.launch_impatient().await;
        for status in REDIRECTS {
            for target in [&closed, &silent] {
                let (entered, _) = redirecting_to(status, target);
                within(limit, app.submit_bridge_url(&entered)).await;
                assert_eq!(
                    app.screen(),
                    &Screen::BridgeUrl {
                        notice: Some(Notice::BridgeUrlUnreachable)
                    },
                    "{status} to {target:?}"
                );
                assert_eq!(
                    notice_texts(&mut app).await,
                    both(Text::ErrorBridgeUrlUnreachable)
                );
                assert_eq!(device.launch().await.bridge_url(), None, "{status}");
            }
        }
    });
}

#[test]
fn a_stored_address_that_starts_redirecting_gets_no_token_and_keeps_the_session() {
    let (bridge, abs, _) = bridge_with_abs();
    let bridge_address = bridge.url().strip_prefix("http://").unwrap().to_owned();
    run(async || {
        let user = abs.new_user().await;
        for status in REDIRECTS {
            // Where the redirects lead: the same Bridge, behind another port.
            let (target, target_log) = proxy(&bridge_address, |_, _| false);
            let redirecting = Arc::new(AtomicBool::new(false));
            let (stored, _) = proxy_answering(&bridge_address, {
                let redirecting = Arc::clone(&redirecting);
                move |_, request| {
                    redirecting
                        .load(Ordering::SeqCst)
                        .then(|| redirect(status, &target, request))
                }
            });
            let device = Device::new();
            let mut app = device.launch().await;
            app.submit_bridge_url(&stored).await;
            app.log_in(abs.base_url(), ApiKey::new(&user.api_key.key))
                .await;
            assert_on_home(&app);
            let before = session(&app);

            redirecting.store(true, Ordering::SeqCst);
            app.open_home().await;
            assert_eq!(
                app.screen(),
                &Screen::Home {
                    home: None,
                    notice: Some(Notice::Api(ApiError::BridgeUnreachable))
                },
                "{status}"
            );
            drop(app);

            let mut relaunched = device.launch().await;
            assert_eq!(
                relaunched.screen(),
                &Screen::Settings {
                    notice: Some(Notice::Api(ApiError::BridgeUnreachable))
                },
                "{status}"
            );
            assert_eq!(
                notice_texts(&mut relaunched).await,
                both(Text::ErrorBridgeUnreachable)
            );
            assert_eq!(session(&relaunched), before, "{status}");
            // The redirects weren't followed: the token went nowhere else, and the session
            // still holds on the Bridge.
            assert!(target_log.lock().unwrap().is_empty(), "{status}");
            assert_eq!(bridge.api().current_user(&before).await, before.user);
        }
    });
}

#[test]
fn login_with_an_api_key_opens_a_session_and_shows_home() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = device.launch().await;
        app.submit_bridge_url(bridge.url()).await;
        // As pasted, with a line break.
        app.log_in(
            abs.base_url(),
            ApiKey::new(format!(" {}\n", user.api_key.key)),
        )
        .await;
        assert_eq!(app.screen(), &fresh_home(&abs, None));

        let stored = app.session().expect("logged in");
        assert_eq!(
            stored.library_server,
            LibraryServer {
                base_url: abs.base_url().to_owned(),
                name: Some("Home".to_owned()),
            }
        );
        assert_eq!(stored.user.username, user.username);
        assert_eq!(app.bridge_url(), Some(bridge.url()));
        // The Bridge knows the session as this user's.
        assert_eq!(bridge.api().current_user(&session(&app)).await, stored.user);

        // The device keeps the session, readable by its owner only, and not the key.
        let file = std::fs::read_to_string(device.path()).unwrap();
        assert!(!file.contains(&user.api_key.key));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(device.path())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    });
}

#[test]
fn a_rejected_key_or_unreachable_library_server_shows_a_translated_message() {
    let (bridge, abs, unreachable) = bridge_with_abs();
    let device = Device::with_locale("de-DE");
    run(async || {
        let user = abs.new_user().await;
        let mut app = device.launch().await;
        app.submit_bridge_url(bridge.url()).await;

        app.log_in(abs.base_url(), ApiKey::new("not-a-key")).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::ApiKeyRejected))
        );
        assert_eq!(app.session(), None);
        assert_eq!(
            notice_texts(&mut app).await,
            both(Text::ErrorApiKeyRejected)
        );

        app.log_in(&unreachable, ApiKey::new(&user.api_key.key))
            .await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::LibraryServerUnreachable))
        );
        assert_eq!(app.session(), None);
    });
}

#[test]
fn a_session_lasts_across_launches_until_logout() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let app = logged_in(&device, &bridge, &abs, &user).await;
        let before = session(&app);
        drop(app);

        let mut app = device.launch().await;
        assert_eq!(app.screen(), &fresh_home(&abs, None));
        assert_eq!(session(&app), before);

        app.log_out().await;
        assert!(
            matches!(app.screen(), Screen::Login { notice: None, .. }),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert_eq!(
            bridge.api().current_user_error(&before).await.1,
            ApiError::SessionInvalid
        );

        let relaunched = device.launch().await;
        assert!(matches!(
            relaunched.screen(),
            Screen::Login { notice: None, .. }
        ));
        assert_eq!(relaunched.session(), None);
    });
}

#[test]
fn a_revoked_key_ends_the_session_at_the_next_launch_with_a_translated_message() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::with_locale("de-AT");
    run(async || {
        let user = abs.new_user().await;
        logged_in(&device, &bridge, &abs, &user).await;
        abs.delete_api_key(&user.api_key).await;

        let mut app = device.launch().await;
        assert!(
            matches!(app.screen(), Screen::Login { library_servers, notice: Some(Notice::Api(ApiError::ApiKeyRejected)) } if library_servers.len() == 2),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert_eq!(app.language(), Language::German);
        assert_eq!(
            notice_texts(&mut app).await,
            both(Text::ErrorApiKeyRejected)
        );

        // Forgotten on the device, so the next launch asks for a key without a message.
        let relaunched = device.launch().await;
        assert!(matches!(
            relaunched.screen(),
            Screen::Login { notice: None, .. }
        ));
    });
}

#[test]
fn a_session_the_bridge_ended_is_forgotten_at_the_next_launch() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let before = session(&logged_in(&device, &bridge, &abs, &user).await);
        // Ended elsewhere, through the Bridge.
        bridge.api().logout(&before).await;

        let mut app = device.launch().await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::SessionInvalid))
        );
        // Login with the list the App fetched to tell this apart from an unconfigured server.
        assert!(
            matches!(app.screen(), Screen::Login { library_servers, .. } if library_servers.len() == 2),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert_eq!(
            notice_texts(&mut app).await,
            both(Text::ErrorSessionInvalid)
        );

        let relaunched = device.launch().await;
        assert!(matches!(
            relaunched.screen(),
            Screen::Login { notice: None, .. }
        ));
        assert_eq!(relaunched.session(), None);
    });
}

#[test]
fn a_session_whose_library_server_is_unconfigured_for_a_while_stays() {
    let (mut bridge, abs, unreachable) = bridge_with_abs();
    let device = Device::with_locale("de-DE");
    run(async move || {
        let user = abs.new_user().await;
        let before = session(&logged_in(&device, &bridge, &abs, &user).await);

        // The operator takes the Library Server out of the configuration for a while.
        restart_bridge(&mut bridge, &device, &library_server_toml(&unreachable));
        let mut app = device.launch().await;
        assert_eq!(
            app.screen(),
            &Screen::Settings {
                notice: Some(Notice::SessionLibraryServerNotConfigured)
            }
        );
        assert_eq!(session(&app), before);
        assert_eq!(
            notice_texts(&mut app).await,
            both(Text::ErrorSessionLibraryServerNotConfigured)
        );

        // Back in the configuration: the session kept on the device works again.
        restart_bridge(&mut bridge, &device, &home_config(&abs, &unreachable));
        let app = device.launch().await;
        assert_eq!(app.screen(), &fresh_home(&abs, None));
        assert_eq!(session(&app), before);
        assert_eq!(bridge.api().current_user(&before).await, before.user);
    });
}

#[test]
fn a_failed_library_server_listing_after_session_invalid_keeps_the_session() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let before = session(&logged_in(&device, &bridge, &abs, &user).await);
        bridge.api().logout(&before).await;
        // The Bridge answers `session_invalid`, then can't be reached for the listing that
        // would tell an ended session from an unconfigured Library Server.
        let (proxy, log) = bridge_then_gone(bridge.url());
        device.edit(|json| json["bridge_url"] = proxy.clone().into());

        let app = device.launch().await;
        assert_eq!(
            app.screen(),
            &Screen::Settings {
                notice: Some(Notice::Api(ApiError::BridgeUnreachable))
            }
        );
        assert_eq!(session(&app), before);
        // The Bridge itself answered `session_invalid` (401), and the App then asked for the
        // list: not a failed first call that keeps the session anyway.
        let seen = log.lock().unwrap().clone();
        assert!(
            matches!(&seen[..], [current_user, answer, listing]
                if current_user.starts_with("GET /api/me ")
                    && answer.starts_with("HTTP/1.1 401 ")
                    && listing.starts_with("GET /api/library-servers ")),
            "{seen:?}"
        );
        // Kept on the device: the next launch, with the Bridge gone, still holds it.
        assert_eq!(session(&device.launch().await), before);
    });
}

#[test]
fn an_unreachable_bridge_keeps_the_session_at_launch() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async move || {
        let user = abs.new_user().await;
        let before = session(&logged_in(&device, &bridge, &abs, &user).await);
        drop(bridge);

        let app = device.launch().await;
        assert_eq!(
            app.screen(),
            &Screen::Settings {
                notice: Some(Notice::Api(ApiError::BridgeUnreachable))
            }
        );
        assert_eq!(app.session().map(|stored| &stored.user), Some(&before.user));
    });
}

#[test]
fn a_bridge_that_never_answers_counts_as_unreachable() {
    let (bridge, abs, _) = bridge_with_abs();
    let silent = format!("http://{}", silent_server());
    let device = Device::new();
    let limit = SHORT_CALL_TIMEOUT * 10;
    run(async || {
        let user = abs.new_user().await;
        let before = session(&logged_in(&device, &bridge, &abs, &user).await);
        // The Bridge's address now leads to something that accepts and never answers.
        device.edit(|json| json["bridge_url"] = silent.clone().into());

        let mut app = within(limit, device.launch_impatient()).await;
        assert_eq!(
            app.screen(),
            &Screen::Settings {
                notice: Some(Notice::Api(ApiError::BridgeUnreachable))
            }
        );
        assert_eq!(app.session().map(|stored| &stored.user), Some(&before.user));

        within(limit, app.log_out()).await;
        assert_eq!(app.session(), None);
        let relaunched = within(limit, device.launch_impatient()).await;
        assert_eq!(relaunched.session(), None);

        let fresh = Device::new();
        let mut app = fresh.launch_impatient().await;
        within(limit, app.submit_bridge_url(&silent)).await;
        assert_eq!(app.screen().notice(), Some(&Notice::BridgeUrlUnreachable));
        assert_eq!(fresh.launch().await.bridge_url(), None);

        // The App's default bound applies too (15 s; `within` fails long after).
        let mut app = fresh.launch().await;
        within(Duration::from_secs(25), app.submit_bridge_url(&silent)).await;
        assert_eq!(app.screen().notice(), Some(&Notice::BridgeUrlUnreachable));
    });
}

#[test]
fn a_slow_library_server_is_named_and_not_mistaken_for_an_unreachable_bridge() {
    // The Bridge gives up on a Library Server after 10 seconds; the App waits longer.
    let silent = format!("http://{}", silent_server());
    let bridge = TestBridge::start(&named_library_server_toml(&silent, "Slow"));
    let device = Device::new();
    run(async || {
        let mut app = device.launch().await;
        app.submit_bridge_url(bridge.url()).await;
        app.log_in(&silent, ApiKey::new("any-key")).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::LibraryServerUnreachable))
        );
    });
}

#[test]
fn a_captive_portal_at_the_stored_address_keeps_the_session() {
    let (bridge, abs, _) = bridge_with_abs();
    let html = html_page_server();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let before = session(&logged_in(&device, &bridge, &abs, &user).await);
        device.edit(|json| json["bridge_url"] = html.clone().into());

        let mut app = device.launch().await;
        assert_eq!(
            app.screen(),
            &Screen::Settings {
                notice: Some(Notice::Api(ApiError::BridgeUnreachable))
            }
        );
        assert_eq!(app.session().map(|stored| &stored.user), Some(&before.user));
        // Settings can't change the address, so the message doesn't say to check it.
        assert_eq!(
            notice_texts(&mut app).await,
            both(Text::ErrorBridgeUnreachable)
        );
    });
}

#[test]
fn the_account_is_refreshed_at_launch() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async move || {
        let user = abs.new_user().await;
        logged_in(&device, &bridge, &abs, &user).await;
        let renamed = format!("{}-renamed", user.username);
        abs.rename_user(&user.id, &renamed).await;

        let app = device.launch().await;
        assert_eq!(app.screen(), &fresh_home(&abs, None));
        assert_eq!(app.session().unwrap().user.username, renamed);

        // Remembered: shown even when the Bridge can't confirm it.
        drop(bridge);
        let app = device.launch_impatient().await;
        assert_eq!(app.session().unwrap().user.username, renamed);
    });
}

#[test]
fn logout_forgets_the_session_even_when_the_bridge_is_unreachable() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async move || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        drop(bridge);

        app.log_out().await;
        assert_eq!(
            app.screen(),
            &Screen::Login {
                library_servers: Vec::new(),
                notice: Some(Notice::Api(ApiError::BridgeUnreachable)),
            }
        );
        assert_eq!(device.launch().await.session(), None);
    });
}

#[test]
fn failed_saves_are_reported_until_a_save_succeeds() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async move || {
        let user = abs.new_user().await;

        // Entering the address.
        device.fail_saves.store(true, Ordering::SeqCst);
        let mut app = device.launch().await;
        app.submit_bridge_url(bridge.url()).await;
        assert!(matches!(
            app.screen(),
            Screen::Login {
                notice: Some(Notice::StorageSave),
                ..
            }
        ));
        device.fail_saves.store(false, Ordering::SeqCst);
        assert_eq!(device.launch().await.bridge_url(), None);

        // Logging in.
        let mut app = device.launch().await;
        app.submit_bridge_url(bridge.url()).await;
        device.fail_saves.store(true, Ordering::SeqCst);
        app.log_in(abs.base_url(), ApiKey::new(&user.api_key.key))
            .await;
        assert_eq!(app.screen(), &fresh_home(&abs, Some(Notice::StorageSave)));
        assert_eq!(app.text(Text::ErrorStorageSave), notice_text(&app));

        // Picking a language: a working save clears the notice; a failing one, from a clean
        // screen, shows it again.
        device.fail_saves.store(false, Ordering::SeqCst);
        app.set_language(LanguageChoice::English).await;
        assert_eq!(app.screen().notice(), None);
        device.fail_saves.store(true, Ordering::SeqCst);
        app.set_language(LanguageChoice::German).await;
        assert_eq!(app.screen().notice(), Some(&Notice::StorageSave));
        assert_eq!(app.language(), Language::German);
        device.fail_saves.store(false, Ordering::SeqCst);
        app.set_language(LanguageChoice::English).await;
        assert_eq!(app.screen().notice(), None);

        // Logging out with the Bridge gone and the device failing.
        drop(bridge);
        device.fail_saves.store(true, Ordering::SeqCst);
        app.log_out().await;
        assert_eq!(app.session(), None);
        assert_eq!(app.screen().notice(), Some(&Notice::LogoutNotSaved));
        assert_eq!(
            notice_text(&app),
            i18n::text(Language::English, Text::ErrorLogoutNotSaved)
        );
        // Saving the logged-out state later clears it.
        device.fail_saves.store(false, Ordering::SeqCst);
        app.set_language(LanguageChoice::German).await;
        assert_eq!(app.screen().notice(), None);
        assert_eq!(device.launch_impatient().await.session(), None);
    });
}

#[test]
fn a_revocation_at_launch_that_cannot_be_saved_is_found_again() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        logged_in(&device, &bridge, &abs, &user).await;
        abs.delete_api_key(&user.api_key).await;

        device.fail_saves.store(true, Ordering::SeqCst);
        let app = device.launch().await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::ApiKeyRejected))
        );
        assert_eq!(app.session(), None);

        // Still on the device, so the next launch checks it again; the Bridge ended it.
        device.fail_saves.store(false, Ordering::SeqCst);
        let app = device.launch().await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::SessionInvalid))
        );
        assert_eq!(device.launch().await.screen().notice(), None);
    });
}

#[test]
fn an_unreadable_device_file_is_set_aside_and_reported() {
    let device = Device::new();
    run(async || {
        // An earlier unreadable file stays.
        std::fs::write(device.dir.path().join("app.json.bad"), b"earlier").unwrap();
        std::fs::write(device.path(), b"{ not json").unwrap();

        let mut app = device.launch().await;
        assert_eq!(
            app.screen(),
            &Screen::BridgeUrl {
                notice: Some(Notice::StorageLoad)
            }
        );
        assert_eq!(notice_texts(&mut app).await, both(Text::ErrorStorageLoad));
        let dir = device.dir.path();
        assert_eq!(std::fs::read(dir.join("app.json.bad")).unwrap(), b"earlier");
        assert_eq!(
            std::fs::read(dir.join("app.json.bad.2")).unwrap(),
            b"{ not json"
        );

        // A file the App may not even read is set aside too.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::remove_file(device.path()).unwrap();
            std::fs::write(device.path(), b"{}").unwrap();
            std::fs::set_permissions(device.path(), std::fs::Permissions::from_mode(0o000))
                .unwrap();
            // Root reads it anyway; then there's nothing to test here.
            if std::fs::read(device.path()).is_err() {
                let app = device.launch().await;
                assert_eq!(app.screen().notice(), Some(&Notice::StorageLoad));
                assert!(dir.join("app.json.bad.3").exists());
            } else {
                std::fs::remove_file(device.path()).unwrap();
            }
        }

        // Every set-aside above removed the original.
        assert!(!device.path().exists());
        assert_eq!(
            device.launch().await.screen(),
            &Screen::BridgeUrl { notice: None }
        );
    });
}

#[cfg(unix)]
#[test]
fn an_unreadable_device_file_that_cannot_be_set_aside_is_left_alone() {
    use std::os::unix::fs::PermissionsExt;
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        std::fs::write(device.path(), b"{ not json").unwrap();
        let dir = device.dir.path();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root writes there anyway; then there's nothing to test.
        let probe = dir.join("probe");
        if std::fs::write(&probe, b"").is_ok() {
            std::fs::remove_file(&probe).unwrap();
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            eprintln!("skipped: running with privileges that ignore directory permissions");
            return;
        }

        let mut app = device.launch().await;
        assert_eq!(
            app.screen(),
            &Screen::BridgeUrl {
                notice: Some(Notice::StorageStuck)
            }
        );
        assert_eq!(notice_texts(&mut app).await, both(Text::ErrorStorageStuck));
        // Usable for this launch, without touching the file, and every change says it won't
        // be kept.
        app.submit_bridge_url(bridge.url()).await;
        assert!(matches!(
            app.screen(),
            Screen::Login {
                notice: Some(Notice::StorageStuck),
                ..
            }
        ));
        // Logging in and out: nothing of this launch was written, so logging out doesn't
        // claim the device still holds a session.
        app.log_in(abs.base_url(), ApiKey::new(&user.api_key.key))
            .await;
        assert_eq!(app.screen(), &fresh_home(&abs, Some(Notice::StorageStuck)));
        // Logging in again replaces the session and ends the old one: the file never held it.
        let replaced = session(&app);
        log_in_elsewhere(&mut app, abs.base_url(), &user).await;
        assert_eq!(app.screen(), &fresh_home(&abs, Some(Notice::StorageStuck)));
        assert_eq!(
            bridge.api().current_user_error(&replaced).await.1,
            ApiError::SessionInvalid
        );
        app.log_out().await;
        assert_eq!(app.screen().notice(), Some(&Notice::StorageStuck));
        assert_eq!(notice_texts(&mut app).await, both(Text::ErrorStorageStuck));
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(std::fs::read(device.path()).unwrap(), b"{ not json");
        assert_eq!(device.files(), ["app.json"]);
    });
}

#[test]
fn an_unknown_language_or_a_session_without_a_bridge_starts_cleanly() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let before = session(&logged_in(&device, &bridge, &abs, &user).await);

        // A language from a newer App: the session and address stay.
        device.edit(|json| json["language"] = "klingon".into());
        let app = device.launch().await;
        assert_eq!(app.screen(), &fresh_home(&abs, None));
        assert_eq!(app.language_choice(), LanguageChoice::System);
        assert_eq!(app.session().map(|stored| &stored.user), Some(&before.user));

        // A session without the Bridge it belongs to can't be used.
        device.edit(|json| json["bridge_url"] = serde_json::Value::Null);
        let app = device.launch().await;
        assert_eq!(app.screen(), &Screen::BridgeUrl { notice: None });
        assert_eq!(app.session(), None);
    });
}

#[test]
fn the_language_follows_the_device_unless_settings_overrides_it() {
    run(async || {
        let german = Device::with_locale("de-DE");
        let mut app = german.launch().await;
        assert_eq!(app.language(), Language::German);
        assert_eq!(
            app.text(Text::BridgeUrlTitle),
            i18n::text(Language::German, Text::BridgeUrlTitle)
        );

        let other = Device::with_locale("fr-FR");
        assert_eq!(other.launch().await.language(), Language::English);

        app.set_language(LanguageChoice::English).await;
        assert_eq!(app.language(), Language::English);
        assert_eq!(
            app.text(Text::BridgeUrlTitle),
            i18n::text(Language::English, Text::BridgeUrlTitle)
        );
        let relaunched = german.launch().await;
        assert_eq!(relaunched.language_choice(), LanguageChoice::English);
        assert_eq!(relaunched.language(), Language::English);

        app.set_language(LanguageChoice::System).await;
        assert_eq!(german.launch().await.language(), Language::German);
    });
}

#[test]
fn a_podcasts_episodes_are_filtered_by_the_persons_progress() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        abs.set_progress(&user, &seeded.podcast, Some(&seeded.episodes[0]), 0.0, true)
            .await;
        abs.set_progress(
            &user,
            &seeded.podcast,
            Some(&seeded.episodes[1]),
            300.0,
            false,
        )
        .await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        assert!(!app.can_go_back());

        app.open_library(podcasts(&abs)).await;
        let library = Screen::Library {
            library: podcasts(&abs),
            entries: vec![LibraryEntry {
                id: seeded.podcast.clone(),
                title: "The Clacks Hour".into(),
                author: Some("Ankh-Morpork Radio".into()),
            }],
            notice: None,
        };
        assert_eq!(app.screen(), &library);

        let episodes = |app: &App| match app.screen() {
            // The filter the Bridge says it applied.
            Screen::Podcast { podcast, .. } => (
                podcast.filter,
                podcast
                    .episodes
                    .iter()
                    .map(|episode| episode.title.clone())
                    .collect::<Vec<_>>(),
            ),
            screen => panic!("{screen:?}"),
        };
        app.open_entry(&seeded.podcast).await;
        assert_eq!(
            episodes(&app),
            (
                EpisodeFilter::Unfinished,
                vec!["Episode 3".into(), "Episode 2".into()]
            )
        );
        app.filter_episodes(EpisodeFilter::Finished).await;
        assert_eq!(
            episodes(&app),
            (EpisodeFilter::Finished, vec!["Episode 1".into()])
        );
        app.filter_episodes(EpisodeFilter::All).await;
        assert_eq!(
            episodes(&app),
            (
                EpisodeFilter::All,
                vec!["Episode 3".into(), "Episode 2".into(), "Episode 1".into()]
            )
        );
        // What each episode's row says, in both languages.
        let rows = |app: &App| match app.screen() {
            Screen::Podcast { podcast, .. } => podcast
                .episodes
                .iter()
                .map(|episode| i18n::episode_summary(app.language(), episode))
                .collect::<Vec<_>>(),
            screen => panic!("{screen:?}"),
        };
        assert_eq!(
            texts_of(&mut app, rows).await,
            (
                vec![
                    "March 31, 2026 · Not started".to_owned(),
                    "February 15, 2026 · 10 min left".to_owned(),
                    "January 1, 2026 · Finished".to_owned(),
                ],
                vec![
                    "31. März 2026 · Nicht begonnen".to_owned(),
                    "15. Februar 2026 · noch 10 Min.".to_owned(),
                    "1. Januar 2026 · Beendet".to_owned(),
                ],
            )
        );

        // Back the way it came.
        app.go_back();
        assert_eq!(app.screen(), &library);
        app.go_back();
        assert_on_home(&app);
        assert!(!app.can_go_back());
    });
}

#[test]
fn an_audiobook_shows_its_details_progress_and_chapters_in_english_and_german() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        abs.set_progress(&user, &seeded.long_book, None, 600.0, false)
            .await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;

        app.open_library(audiobooks(&abs)).await;
        let Screen::Library { entries, .. } = app.screen() else {
            panic!("{:?}", app.screen());
        };
        let titles: Vec<_> = entries.iter().map(|entry| entry.title.as_str()).collect();
        assert_eq!(titles, ["Silence", "The Long Book"]);

        app.open_entry(&seeded.long_book).await;
        let Screen::Item { item, notice: None } = app.screen() else {
            panic!("{:?}", app.screen());
        };
        assert_eq!(
            (
                item.title.as_str(),
                item.author.as_deref(),
                item.description.as_deref()
            ),
            (
                "The Long Book",
                Some("Pratchett"),
                Some("A book that goes on.")
            )
        );
        assert_eq!(
            item.progress,
            Some(Progress {
                current_time: 600.0,
                finished: false
            })
        );
        assert_eq!(
            i18n::chapter_rows(item),
            [
                ("01 - Part One", "0:00".to_owned()),
                ("02 - Part Two", "40:00".to_owned()),
                ("03 - Part Three", "1:10:00".to_owned()),
            ]
        );
        let item = item.clone();
        let facts = |app: &App| i18n::item_facts(app.language(), &item);
        assert_eq!(
            texts_of(&mut app, facts).await,
            (
                vec![
                    (Text::ItemProgress, "1 h 2 min left".to_owned()),
                    (Text::ItemDuration, "1 h 12 min".to_owned()),
                ],
                vec![
                    (Text::ItemProgress, "noch 1 Std. 2 Min.".to_owned()),
                    (Text::ItemDuration, "1 Std. 12 Min.".to_owned()),
                ],
            )
        );

        app.go_back();
        app.go_back();
        assert_on_home(&app);
    });
}

#[test]
fn an_episode_shows_its_podcast_publish_date_and_progress() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::with_locale("de-DE");
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        app.open_library(podcasts(&abs)).await;
        app.open_podcast(&seeded.podcast).await;

        app.open_episode(&seeded.episodes[2]).await;
        let Screen::Item { item, notice: None } = app.screen() else {
            panic!("{:?}", app.screen());
        };
        assert_eq!(
            (
                item.title.as_str(),
                item.podcast.as_deref(),
                item.published_at
            ),
            (
                "Episode 3",
                Some("The Clacks Hour"),
                Some(EPISODE_PUBLISHED_AT[2])
            )
        );
        assert!(item.chapters.is_empty());
        let item = item.clone();
        let facts = |app: &App| i18n::item_facts(app.language(), &item);
        assert_eq!(
            texts_of(&mut app, facts).await,
            (
                vec![
                    (Text::ItemProgress, "Not started".to_owned()),
                    (Text::ItemDuration, "1 h 6 min".to_owned()),
                    (Text::ItemPublished, "March 31, 2026".to_owned()),
                ],
                vec![
                    (Text::ItemProgress, "Nicht begonnen".to_owned()),
                    (Text::ItemDuration, "1 Std. 6 Min.".to_owned()),
                    (Text::ItemPublished, "31. März 2026".to_owned()),
                ],
            )
        );

        // Back to the episodes, as they were.
        app.go_back();
        assert!(
            matches!(app.screen(), Screen::Podcast { podcast, .. } if podcast.filter == EpisodeFilter::Unfinished && podcast.episodes.len() == 3),
            "{:?}",
            app.screen()
        );
    });
}

/// Home leads to the Libraries, and Back returns to it; Settings leads back to Home, the
/// logged-in root (Groups too, see `the_groups_screen_shows_each_group_and_what_it_plays`).
#[test]
fn home_is_the_root_the_libraries_and_settings_lead_back_to() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        assert!(!app.can_go_back());

        app.open_libraries().await;
        assert_eq!(app.screen(), &libraries(&abs));
        assert!(app.can_go_back());
        app.go_back();
        assert_eq!(app.screen(), &fresh_home(&abs, None));

        app.open_settings();
        assert_eq!(app.screen(), &Screen::Settings { notice: None });
        assert!(!app.can_go_back());
        app.open_home().await;
        assert_eq!(app.screen(), &fresh_home(&abs, None));
        assert!(!app.can_go_back());
    });
}

/// Progress `current_time` seconds in, not Finished.
fn started(current_time: f64) -> Option<Progress> {
    Some(Progress {
        current_time,
        finished: false,
    })
}

/// Home with `continue_listening` and `latest_episodes`, without a notice.
fn home_listing(continue_listening: Vec<HomeEntry>, latest_episodes: Vec<HomeEntry>) -> Screen {
    Screen::Home {
        home: Some(Home {
            continue_listening,
            latest_episodes,
        }),
        notice: None,
    }
}

#[test]
fn home_lists_what_the_person_is_in_the_middle_of_and_the_latest_episodes() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        abs.set_progress(&user, &seeded.long_book, None, 3000.0, false)
            .await;
        // Apart in Audiobookshelf's update times (milliseconds), which order the list.
        tokio::time::sleep(Duration::from_millis(20)).await;
        abs.set_progress(
            &user,
            &seeded.podcast,
            Some(&seeded.episodes[1]),
            300.0,
            false,
        )
        .await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        let continue_listening = vec![
            home_episode(&abs, 1, started(300.0)),
            home_long_book(&abs, started(3000.0)),
        ];
        let latest_episodes = vec![
            home_episode(&abs, 2, None),
            home_episode(&abs, 1, started(300.0)),
            home_episode(&abs, 0, None),
        ];
        let home = home_listing(continue_listening.clone(), latest_episodes.clone());
        assert_eq!(app.screen(), &home);

        // What each row says under its title, in both languages: both lists, in order.
        let rows = |app: &App| {
            let Screen::Home {
                home: Some(home), ..
            } = app.screen()
            else {
                panic!("{:?}", app.screen());
            };
            home.continue_listening
                .iter()
                .chain(&home.latest_episodes)
                .map(|entry| i18n::home_entry_summary(app.language(), entry))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts_of(&mut app, rows).await,
            (
                vec![
                    "The Clacks Hour · February 15, 2026 · 10 min left".to_owned(),
                    "Pratchett · 22 min left".to_owned(),
                    "The Clacks Hour · March 31, 2026 · Not started".to_owned(),
                    "The Clacks Hour · February 15, 2026 · 10 min left".to_owned(),
                    "The Clacks Hour · January 1, 2026 · Not started".to_owned(),
                ],
                vec![
                    "The Clacks Hour · 15. Februar 2026 · noch 10 Min.".to_owned(),
                    "Pratchett · noch 22 Min.".to_owned(),
                    "The Clacks Hour · 31. März 2026 · Nicht begonnen".to_owned(),
                    "The Clacks Hour · 15. Februar 2026 · noch 10 Min.".to_owned(),
                    "The Clacks Hour · 1. Januar 2026 · Nicht begonnen".to_owned(),
                ],
            )
        );

        // Each row opens its Item's screen; Back returns to Home as it was.
        for entry in continue_listening.iter().chain(&latest_episodes) {
            app.open_item(entry.id.clone()).await;
            let item = shown_item(&app);
            assert_eq!((&item.id, &item.title), (&entry.id, &entry.title));
            assert_eq!(item.progress, entry.progress);
            app.go_back();
            assert_eq!(app.screen(), &home);
            assert!(!app.can_go_back());
        }
    });
}

/// A user who sees only the audiobooks and has listened to nothing gets Home with both lists
/// empty.
#[test]
fn home_without_anything_to_list_is_empty() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs
            .new_user_seeing(&[&abs.seeded().audiobook_library])
            .await;
        let app = logged_in(&device, &bridge, &abs, &user).await;
        assert_eq!(app.screen(), &home_listing(Vec::new(), Vec::new()));
    });
}

/// Marking an Item opened from Home Finished takes it off Home's lists on the way back: Home
/// is read again from the Bridge. Marking it unfinished brings an episode back.
#[test]
fn an_item_marked_from_home_shows_on_home_on_the_way_back() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        abs.set_progress(&user, &seeded.long_book, None, 3000.0, false)
            .await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        let latest = |third: Option<HomeEntry>| {
            third
                .into_iter()
                .chain([home_episode(&abs, 1, None), home_episode(&abs, 0, None)])
                .collect::<Vec<_>>()
        };
        assert_eq!(
            app.screen(),
            &home_listing(
                vec![home_long_book(&abs, started(3000.0))],
                latest(Some(home_episode(&abs, 2, None)))
            )
        );

        app.open_item(home_long_book(&abs, None).id).await;
        app.mark_finished(true).await;
        app.go_back();
        assert_eq!(
            app.screen(),
            &home_listing(Vec::new(), latest(Some(home_episode(&abs, 2, None))))
        );
        assert_eq!(
            abs.progress(&user, &seeded.long_book, None).await,
            Some((3000.0, true))
        );

        let episode_3 = home_episode(&abs, 2, None).id;
        app.open_item(episode_3.clone()).await;
        app.mark_finished(true).await;
        app.go_back();
        assert_eq!(app.screen(), &home_listing(Vec::new(), latest(None)));
        assert_eq!(
            abs.progress(&user, &seeded.podcast, Some(&seeded.episodes[2]))
                .await,
            Some((0.0, true))
        );

        app.open_item(episode_3).await;
        app.mark_finished(false).await;
        app.go_back();
        assert_eq!(
            app.screen(),
            &home_listing(
                Vec::new(),
                latest(Some(home_episode(&abs, 2, started(0.0))))
            )
        );
        assert!(!app.can_go_back());
    });
}

/// A Bridge with two Library Servers that are both the shared Audiobookshelf: "Home" at its own
/// address and "Second" behind a [`proxy`], which the Bridge can't tell from another
/// Audiobookshelf. Returns Second's base URL.
fn bridge_with_two_library_servers() -> (TestBridge, Arc<Audiobookshelf>, String) {
    let abs = Audiobookshelf::shared();
    let (second, _) = proxy(abs.address(), |_, _| false);
    let config = format!(
        "{}{}",
        named_library_server_toml(abs.base_url(), "Home"),
        named_library_server_toml(&second, "Second"),
    );
    (TestBridge::start(&config), abs, second)
}

/// A user for Home who sees only the audiobooks, and one for Second who sees only the podcasts.
async fn users_seeing_apart(abs: &Audiobookshelf) -> (AbsUser, AbsUser) {
    let seeded = abs.seeded();
    (
        abs.new_user_seeing(&[&seeded.audiobook_library]).await,
        abs.new_user_seeing(&[&seeded.podcast_library]).await,
    )
}

/// The ids of the entries the Library screen lists.
fn entry_ids(app: &App) -> Vec<String> {
    match app.screen() {
        Screen::Library { entries, .. } => entries.iter().map(|entry| entry.id.clone()).collect(),
        screen => panic!("{screen:?}"),
    }
}

/// The Library Servers (their base URLs) the App offers to switch to.
fn switchable(app: &App) -> Vec<String> {
    app.other_sessions()
        .map(|session| session.library_server_url().to_owned())
        .collect()
}

/// The stored session on `library_server` other than the selected one, to check it with the
/// Bridge.
fn other_session(app: &App, library_server: &str) -> Session {
    app.other_sessions()
        .find(|session| session.library_server_url() == library_server)
        .map(as_session)
        .expect("a session on that Library Server")
}

/// From Settings, logs in to `library_server` as `user`, keeping the sessions there are.
async fn log_in_elsewhere(app: &mut App, library_server: &str, user: &AbsUser) {
    app.open_settings();
    app.open_login().await;
    app.log_in(library_server, ApiKey::new(&user.api_key.key))
        .await;
}

#[test]
fn settings_switch_between_library_servers_without_a_login() {
    let (bridge, abs, second) = bridge_with_two_library_servers();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let (home_user, second_user) = users_seeing_apart(&abs).await;
        let mut app = logged_in_behind(&device, &bridge, abs.base_url(), &home_user).await;
        assert_eq!(app.screen(), &home_seeing(&abs, audiobooks(&abs), None));
        let home = session(&app);

        // Login from Settings lists every Library Server, and Back returns to Settings.
        app.open_settings();
        app.open_login().await;
        assert!(
            matches!(app.screen(), Screen::Login { library_servers, notice: None } if library_servers.len() == 2),
            "{:?}",
            app.screen()
        );
        assert!(app.can_go_back());
        assert!(!app.can_change_bridge_url());
        app.go_back();
        assert_eq!(app.screen(), &Screen::Settings { notice: None });

        // Logging in to the second keeps the first, which the Bridge still accepts.
        log_in_elsewhere(&mut app, &second, &second_user).await;
        assert_eq!(app.screen(), &home_seeing(&abs, podcasts(&abs), None));
        assert!(!app.can_go_back());
        let selected = app.session().expect("logged in");
        assert_eq!(selected.library_server_url(), second);
        assert_eq!(selected.library_server.name.as_deref(), Some("Second"));
        assert_eq!(selected.user.username, second_user.username);
        assert_eq!(switchable(&app), [abs.base_url()]);
        assert_eq!(other_session(&app, abs.base_url()), home);
        assert_eq!(bridge.api().current_user(&home).await, home.user);
        let second_session = session(&app);

        app.open_library(podcasts(&abs)).await;
        assert_eq!(entry_ids(&app), [seeded.podcast.as_str()]);

        // Switching back needs no key: the first Library Server's Home, afresh.
        app.open_settings();
        app.switch_to(abs.base_url()).await;
        assert_eq!(app.screen(), &home_seeing(&abs, audiobooks(&abs), None));
        assert!(!app.can_go_back());
        assert_eq!(session(&app), home);
        assert_eq!(switchable(&app), [second.as_str()]);
        app.open_library(audiobooks(&abs)).await;
        let books = entry_ids(&app);
        assert!(
            !books.is_empty() && !books.contains(&seeded.podcast),
            "{books:?}"
        );
        // Every call now acts on the first Library Server's session: its user doesn't see the
        // podcasts.
        app.go_back();
        app.open_library(podcasts(&abs)).await;
        assert_eq!(
            app.screen(),
            &home_seeing(
                &abs,
                audiobooks(&abs),
                Some(Notice::Api(ApiError::NotFound))
            )
        );
        drop(app);

        // Both stay across launches; the next one starts on the selected Library Server.
        let mut app = device.launch().await;
        assert_eq!(app.screen(), &home_seeing(&abs, audiobooks(&abs), None));
        assert_eq!(session(&app), home);
        app.open_settings();
        app.switch_to(&second).await;
        assert_eq!(app.screen(), &home_seeing(&abs, podcasts(&abs), None));
        assert_eq!(session(&app), second_session);
        drop(app);
        let app = device.launch().await;
        assert_eq!(app.screen(), &home_seeing(&abs, podcasts(&abs), None));
        assert_eq!(other_session(&app, abs.base_url()), home);
    });
}

#[test]
fn ending_one_session_leaves_the_others_to_switch_to() {
    let (bridge, abs, second) = bridge_with_two_library_servers();
    let device = Device::new();
    run(async || {
        let (home_user, second_user) = users_seeing_apart(&abs).await;
        let mut app = logged_in_behind(&device, &bridge, abs.base_url(), &home_user).await;
        let home = session(&app);
        log_in_elsewhere(&mut app, &second, &second_user).await;
        let ended = session(&app);

        // Logout ends only the selected session; Login offers the other, never its data.
        app.log_out().await;
        assert!(
            matches!(app.screen(), Screen::Login { notice: None, .. }),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert_eq!(switchable(&app), [abs.base_url()]);
        assert!(!app.can_change_bridge_url());
        assert_eq!(
            bridge.api().current_user_error(&ended).await.1,
            ApiError::SessionInvalid
        );
        assert_eq!(bridge.api().current_user(&home).await, home.user);
        // Switching back right away, in the same App.
        app.switch_to(abs.base_url()).await;
        assert_eq!(app.screen(), &home_seeing(&abs, audiobooks(&abs), None));
        assert_eq!(session(&app), home);
        drop(app);
        let mut app = device.launch().await;
        assert_eq!(app.screen(), &home_seeing(&abs, audiobooks(&abs), None));

        // A revoked key forgets only its own session.
        log_in_elsewhere(&mut app, &second, &second_user).await;
        assert_eq!(app.screen(), &home_seeing(&abs, podcasts(&abs), None));
        abs.delete_api_key(&second_user.api_key).await;
        app.open_libraries().await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::ApiKeyRejected))
        );
        assert!(matches!(app.screen(), Screen::Login { .. }));
        assert_eq!(app.session(), None);
        assert_eq!(switchable(&app), [abs.base_url()]);
        // The next launch shows Login too, until the person switches.
        let relaunched = device.launch().await;
        assert!(matches!(
            relaunched.screen(),
            Screen::Login { notice: None, .. }
        ));
        assert_eq!(switchable(&relaunched), [abs.base_url()]);
        drop(relaunched);
        app.switch_to(abs.base_url()).await;
        assert_eq!(app.screen(), &home_seeing(&abs, audiobooks(&abs), None));
        assert_eq!(session(&app), home);

        // A selected session ended elsewhere forgets only that one.
        let again = abs.new_user_seeing(&[&abs.seeded().podcast_library]).await;
        log_in_elsewhere(&mut app, &second, &again).await;
        assert_eq!(app.screen(), &home_seeing(&abs, podcasts(&abs), None));
        bridge.api().logout(&session(&app)).await;
        app.open_libraries().await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::SessionInvalid))
        );
        assert!(matches!(app.screen(), Screen::Login { .. }));
        assert_eq!(app.session(), None);
        assert_eq!(switchable(&app), [abs.base_url()]);
        app.switch_to(abs.base_url()).await;
        assert_eq!(app.screen(), &home_seeing(&abs, audiobooks(&abs), None));

        // Ended elsewhere too, the last one: the Bridge address may change again.
        bridge.api().logout(&home).await;
        app.open_libraries().await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::SessionInvalid))
        );
        assert_eq!(app.session(), None);
        assert_eq!(switchable(&app), Vec::<String>::new());
        assert!(app.can_change_bridge_url());
    });
}

#[test]
fn switching_to_a_session_that_ended_meanwhile_forgets_only_it() {
    let (bridge, abs, second) = bridge_with_two_library_servers();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let (home_user, second_user) = users_seeing_apart(&abs).await;
        let mut app = logged_in_behind(&device, &bridge, abs.base_url(), &home_user).await;
        log_in_elsewhere(&mut app, &second, &second_user).await;
        let ended = session(&app);
        app.switch_to(abs.base_url()).await;

        // Ended on the Bridge while not selected: found when switched to, never showing the
        // first Library Server's Libraries under Second.
        bridge.api().logout(&ended).await;
        app.switch_to(&second).await;
        assert!(
            matches!(
                app.screen(),
                Screen::Login {
                    notice: Some(Notice::Api(ApiError::SessionInvalid)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert_eq!(switchable(&app), [abs.base_url()]);
        app.switch_to(abs.base_url()).await;
        assert_eq!(app.screen(), &home_seeing(&abs, audiobooks(&abs), None));

        // Its key revoked while not selected.
        let revoked = abs.new_user_seeing(&[&seeded.podcast_library]).await;
        log_in_elsewhere(&mut app, &second, &revoked).await;
        app.switch_to(abs.base_url()).await;
        abs.delete_api_key(&revoked.api_key).await;
        app.switch_to(&second).await;
        assert!(
            matches!(
                app.screen(),
                Screen::Login {
                    notice: Some(Notice::Api(ApiError::ApiKeyRejected)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert_eq!(switchable(&app), [abs.base_url()]);
        app.switch_to(abs.base_url()).await;
        assert_eq!(app.screen(), &home_seeing(&abs, audiobooks(&abs), None));
        assert_eq!(switchable(&device.launch().await), Vec::<String>::new());
    });
}

#[test]
fn logging_in_again_replaces_that_library_servers_session() {
    let (bridge, abs, second) = bridge_with_two_library_servers();
    let device = Device::new();
    run(async || {
        let (home_user, second_user) = users_seeing_apart(&abs).await;
        let mut app = logged_in_behind(&device, &bridge, abs.base_url(), &home_user).await;
        log_in_elsewhere(&mut app, &second, &second_user).await;
        let replaced = session(&app);

        log_in_elsewhere(&mut app, &second, &second_user).await;
        assert_eq!(app.screen(), &home_seeing(&abs, podcasts(&abs), None));
        let current = session(&app);
        assert_ne!(current.token, replaced.token);
        // One session per Library Server: the old one ended on the Bridge, the first Library
        // Server's untouched.
        assert_eq!(switchable(&app), [abs.base_url()]);
        assert_eq!(
            bridge.api().current_user_error(&replaced).await.1,
            ApiError::SessionInvalid
        );
        assert_eq!(bridge.api().current_user(&current).await, current.user);
        let relaunched = device.launch().await;
        assert_eq!(session(&relaunched), current);
        assert_eq!(switchable(&relaunched), [abs.base_url()]);

        // A replacement the device can't save leaves the session the file still holds usable.
        let mut app = relaunched;
        device.fail_saves.store(true, Ordering::SeqCst);
        log_in_elsewhere(&mut app, &second, &second_user).await;
        assert_eq!(
            app.screen(),
            &home_seeing(&abs, podcasts(&abs), Some(Notice::StorageSave))
        );
        device.fail_saves.store(false, Ordering::SeqCst);
        assert_eq!(bridge.api().current_user(&current).await, current.user);
        assert_eq!(session(&device.launch().await), current);
    });
}

#[test]
fn a_replacement_saved_later_ends_the_replaced_session() {
    let (bridge, abs, second) = bridge_with_two_library_servers();
    let device = Device::new();
    run(async || {
        let (home_user, second_user) = users_seeing_apart(&abs).await;
        let mut app = logged_in_behind(&device, &bridge, abs.base_url(), &home_user).await;
        log_in_elsewhere(&mut app, &second, &second_user).await;
        let replaced = session(&app);

        // The file still holds the replaced session: it stays usable.
        device.fail_saves.store(true, Ordering::SeqCst);
        log_in_elsewhere(&mut app, &second, &second_user).await;
        let current = session(&app);
        assert_ne!(current.token, replaced.token);
        assert_eq!(bridge.api().current_user(&replaced).await, replaced.user);
        app.set_language(LanguageChoice::German).await;
        assert_eq!(app.screen().notice(), Some(&Notice::StorageSave));
        assert_eq!(bridge.api().current_user(&replaced).await, replaced.user);

        // Saved by another action, the replacement ends it.
        device.fail_saves.store(false, Ordering::SeqCst);
        app.set_language(LanguageChoice::English).await;
        assert_eq!(app.screen().notice(), None);
        assert_eq!(
            bridge.api().current_user_error(&replaced).await.1,
            ApiError::SessionInvalid
        );
        assert_eq!(bridge.api().current_user(&current).await, current.user);
        // Ending it left the App calling with the current session.
        app.open_home().await;
        assert_eq!(app.screen(), &home_seeing(&abs, podcasts(&abs), None));
        assert_eq!(session(&device.launch().await), current);
    });
}

#[test]
fn a_replaced_session_not_yet_ended_never_reaches_another_bridge() {
    let (bridge, abs, _) = bridge_with_abs();
    let other_bridge = TestBridge::start(&named_library_server_toml(abs.base_url(), "Home"));
    let other_address = other_bridge
        .url()
        .strip_prefix("http://")
        .expect("an http:// Bridge URL");
    let (other_url, other_log) = proxy(other_address, |_, _| false);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        let replaced = session(&app);

        // Neither the replacement nor the logout after it is saved: the replaced session is
        // kept, and with no session left the Bridge address can change.
        device.fail_saves.store(true, Ordering::SeqCst);
        log_in_elsewhere(&mut app, abs.base_url(), &user).await;
        app.log_out().await;
        assert_eq!(app.screen().notice(), Some(&Notice::LogoutNotSaved));
        assert!(app.can_change_bridge_url());

        device.fail_saves.store(false, Ordering::SeqCst);
        app.change_bridge_url();
        app.submit_bridge_url(&other_url).await;
        assert!(matches!(app.screen(), Screen::Login { notice: None, .. }));
        assert_eq!(app.bridge_url(), Some(other_url.as_str()));
        // Saved, but the replaced session went nowhere: not to the new Bridge, and it is still
        // open on the one that issued it.
        assert_eq!(requests(&other_log, "POST /api/logout"), 0);
        assert_eq!(bridge.api().current_user(&replaced).await, replaced.user);
    });
}

#[test]
fn a_replaced_session_kept_past_a_bridge_change_not_saved_never_reaches_the_new_bridge() {
    let (bridge, abs, _) = bridge_with_abs();
    let other_bridge = TestBridge::start(&named_library_server_toml(abs.base_url(), "Home"));
    let other_address = other_bridge
        .url()
        .strip_prefix("http://")
        .expect("an http:// Bridge URL");
    let (other_url, other_log) = proxy(other_address, |_, _| false);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        let replaced = session(&app);

        // Nothing is saved, the new Bridge address included: the replaced session is kept.
        device.fail_saves.store(true, Ordering::SeqCst);
        log_in_elsewhere(&mut app, abs.base_url(), &user).await;
        app.log_out().await;
        app.change_bridge_url();
        app.submit_bridge_url(&other_url).await;
        assert!(matches!(
            app.screen(),
            Screen::Login {
                notice: Some(Notice::StorageSave),
                ..
            }
        ));
        assert_eq!(app.bridge_url(), Some(other_url.as_str()));

        // The next save that succeeds comes from another action, at the new address.
        device.fail_saves.store(false, Ordering::SeqCst);
        app.set_language(LanguageChoice::German).await;
        assert_eq!(app.screen().notice(), None);
        assert_eq!(requests(&other_log, "POST /api/logout"), 0);
        assert_eq!(bridge.api().current_user(&replaced).await, replaced.user);
    });
}

#[test]
fn a_replaced_session_not_yet_ended_ends_when_the_same_bridge_address_is_entered() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        let replaced = session(&app);
        let url = app.bridge_url().expect("a Bridge address").to_owned();

        device.fail_saves.store(true, Ordering::SeqCst);
        log_in_elsewhere(&mut app, abs.base_url(), &user).await;
        app.log_out().await;
        assert_eq!(bridge.api().current_user(&replaced).await, replaced.user);

        device.fail_saves.store(false, Ordering::SeqCst);
        app.change_bridge_url();
        app.submit_bridge_url(&url).await;
        assert!(matches!(app.screen(), Screen::Login { notice: None, .. }));
        assert_eq!(
            bridge.api().current_user_error(&replaced).await.1,
            ApiError::SessionInvalid
        );
    });
}

#[test]
fn a_session_saved_by_an_earlier_app_stays_logged_in() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let before = session(&logged_in(&device, &bridge, &abs, &user).await);
        // As an App with one session wrote it.
        device.edit(|json| {
            let object = json.as_object_mut().unwrap();
            let sessions = object.remove("sessions").unwrap();
            object.remove("selected");
            object.insert("session".into(), sessions[0].clone());
        });

        let app = device.launch().await;
        assert_eq!(app.screen(), &fresh_home(&abs, None));
        assert_eq!(session(&app), before);
        assert_eq!(
            app.session().unwrap().library_server.name.as_deref(),
            Some("Home")
        );
        // Still logged in after the App saved again in its own shape.
        drop(app);
        let mut app = device.launch().await;
        app.set_language(LanguageChoice::German).await;
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(device.path()).unwrap()).unwrap();
        assert!(json.get("session").is_none(), "{json}");
        assert_eq!(json["sessions"].as_array().map(Vec::len), Some(1), "{json}");
        assert_eq!(session(&device.launch().await), before);
    });
}

#[test]
fn something_no_longer_on_the_library_server_is_named_on_the_screen_shown() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;

        app.open_item(ItemId {
            library_item: "00000000-0000-0000-0000-000000000000".into(),
            episode: None,
        })
        .await;
        assert_eq!(
            app.screen(),
            &fresh_home(&abs, Some(Notice::Api(ApiError::NotFound)))
        );
        assert_eq!(notice_texts(&mut app).await, both(Text::ErrorNotFound));
        assert!(app.session().is_some());
    });
}

#[test]
fn a_key_revoked_while_browsing_ends_the_session() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        abs.delete_api_key(&user.api_key).await;

        app.open_library(audiobooks(&abs)).await;
        assert!(
            matches!(
                app.screen(),
                Screen::Login {
                    notice: Some(Notice::Api(ApiError::ApiKeyRejected)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert!(!app.can_go_back());
        assert_eq!(device.launch().await.session(), None);
    });
}

#[test]
fn home_or_libraries_that_cannot_be_read_are_explained_and_read_on_retry() {
    let (bridge, abs, proxy, failing) = bridge_behind_proxy();
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        // Reading Home lists the Libraries too.
        *failing.lock().unwrap() = Some("GET /api/libraries ");
        let failed = Screen::Home {
            home: None,
            notice: Some(Notice::Api(ApiError::LibraryServerUnreachable)),
        };

        // After login...
        let mut app = logged_in_behind(&device, &bridge, &proxy, &user).await;
        assert_eq!(app.screen(), &failed);
        assert_eq!(
            notice_texts(&mut app).await,
            both(Text::ErrorLibraryServerUnreachable)
        );
        assert!(app.session().is_some());

        // ...and at launch, the session staying.
        let mut app = device.launch().await;
        assert_eq!(app.screen(), &failed);

        *failing.lock().unwrap() = None;
        app.open_home().await;
        assert_eq!(app.screen(), &fresh_home(&abs, None));

        // The Libraries failing keep Home shown, saying why.
        *failing.lock().unwrap() = Some("GET /api/libraries ");
        app.open_libraries().await;
        assert_eq!(
            app.screen(),
            &fresh_home(&abs, Some(Notice::Api(ApiError::LibraryServerUnreachable)))
        );
        assert!(!app.can_go_back());
        *failing.lock().unwrap() = None;
        app.open_libraries().await;
        assert_eq!(app.screen(), &libraries(&abs));
    });
}

/// Libraries that can't be listed from a Home that was read but lists nothing keep its empty
/// lists shown, with the notice: Home itself was read, so it offers no reading it again.
#[test]
fn libraries_that_cannot_be_listed_from_an_empty_home_keep_it_read() {
    let (bridge, abs, proxy, failing) = bridge_behind_proxy();
    let device = Device::new();
    run(async || {
        let user = abs
            .new_user_seeing(&[&abs.seeded().audiobook_library])
            .await;
        let mut app = logged_in_behind(&device, &bridge, &proxy, &user).await;
        assert_eq!(app.screen(), &home_listing(Vec::new(), Vec::new()));

        *failing.lock().unwrap() = Some("GET /api/libraries ");
        app.open_libraries().await;
        assert_eq!(
            app.screen(),
            &Screen::Home {
                home: Some(Home {
                    continue_listening: Vec::new(),
                    latest_episodes: Vec::new(),
                }),
                notice: Some(Notice::Api(ApiError::LibraryServerUnreachable)),
            }
        );
        assert!(!app.can_go_back());
    });
}

/// A podcast Library whose newest episodes can't be read while Home is: one gone or hidden
/// from the user meanwhile (403, 404) lists none of them, the rest of Home stays; an outage
/// fails Home, keeping the session; a rejected key ends the session.
#[test]
fn home_with_a_podcast_library_that_cannot_be_read() {
    let answer: Arc<Mutex<Option<&'static [u8]>>> = Arc::default();
    let newest = format!(
        "GET /api/libraries/{}/recent-episodes",
        Audiobookshelf::shared().seeded().podcast_library
    );
    let (bridge, abs, proxy, _) = bridge_marking_through({
        let answer = Arc::clone(&answer);
        move |request, _| {
            if request.starts_with(newest.as_bytes()) {
                *answer.lock().unwrap()
            } else {
                None
            }
        }
    });
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        abs.set_progress(&user, &abs.seeded().long_book, None, 3000.0, false)
            .await;
        let mut app = logged_in_behind(&device, &bridge, &proxy, &user).await;

        for gone in [FORBIDDEN, NOT_FOUND] {
            *answer.lock().unwrap() = Some(gone);
            app.open_home().await;
            assert_eq!(
                app.screen(),
                &home_listing(vec![home_long_book(&abs, started(3000.0))], Vec::new())
            );
        }

        *answer.lock().unwrap() = Some(UNAVAILABLE);
        app.open_home().await;
        assert_eq!(
            app.screen(),
            &Screen::Home {
                home: None,
                notice: Some(Notice::Api(ApiError::LibraryServerUnreachable)),
            }
        );
        assert!(app.session().is_some());

        *answer.lock().unwrap() = Some(UNAUTHORIZED);
        app.open_home().await;
        assert!(
            matches!(
                app.screen(),
                Screen::Login {
                    notice: Some(Notice::Api(ApiError::ApiKeyRejected)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
    });
}

/// Home's own reads of the Items in progress and of each listed library item, failing: an
/// outage fails Home, keeping the session; a rejected key ends the session.
#[test]
fn home_whose_items_in_progress_or_items_cannot_be_read() {
    // The request to fail, by its start, and the answer to fail it with.
    type FailedWith = Option<(String, &'static [u8])>;
    let failing: Arc<Mutex<FailedWith>> = Arc::default();
    let (bridge, abs, proxy, _) = bridge_marking_through({
        let failing = Arc::clone(&failing);
        move |request, _| {
            let failing = failing.lock().unwrap();
            let (failed, answer) = failing.as_ref()?;
            request.starts_with(failed.as_bytes()).then_some(*answer)
        }
    });
    let device = Device::new();
    run(async || {
        let long_book = &abs.seeded().long_book;
        for failed in [
            "GET /api/me/items-in-progress".to_owned(),
            format!("GET /api/items/{long_book}?"),
        ] {
            *failing.lock().unwrap() = None;
            let user = abs.new_user().await;
            abs.set_progress(&user, long_book, None, 3000.0, false)
                .await;
            let mut app = logged_in_behind(&device, &bridge, &proxy, &user).await;
            assert_eq!(
                app.screen(),
                &home_listing(
                    vec![home_long_book(&abs, started(3000.0))],
                    (0..3).rev().map(|n| home_episode(&abs, n, None)).collect()
                ),
                "{failed}"
            );

            *failing.lock().unwrap() = Some((failed.clone(), UNAVAILABLE));
            app.open_home().await;
            assert_eq!(
                app.screen(),
                &Screen::Home {
                    home: None,
                    notice: Some(Notice::Api(ApiError::LibraryServerUnreachable)),
                },
                "{failed}"
            );
            assert!(app.session().is_some(), "{failed}");

            *failing.lock().unwrap() = Some((failed.clone(), UNAUTHORIZED));
            app.open_home().await;
            assert!(
                matches!(
                    app.screen(),
                    Screen::Login {
                        notice: Some(Notice::Api(ApiError::ApiKeyRejected)),
                        ..
                    }
                ),
                "{failed}: {:?}",
                app.screen()
            );
            assert_eq!(app.session(), None, "{failed}");
        }
    });
}

/// Home merges the newest episodes of every podcast Library the user can see, newest first.
/// The second podcast Library and its podcast are made up by the proxy, so the shared
/// Audiobookshelf's Libraries stay as other tests know them.
#[test]
fn home_lists_the_newest_episodes_of_every_podcast_library() {
    let seeded = Audiobookshelf::shared().seeded().clone();
    // Published between the seeded Episodes 2 and 3.
    let published_at = EPISODE_PUBLISHED_AT[1] + 1;
    let libraries = ok_json(&serde_json::json!({"libraries": [
        {"id": seeded.audiobook_library, "name": "Audiobooks", "mediaType": "book"},
        {"id": seeded.podcast_library, "name": "Podcasts", "mediaType": "podcast"},
        {"id": "lib-more", "name": "More Podcasts", "mediaType": "podcast"},
    ]}));
    let more = ok_json(&serde_json::json!({"episodes": [
        {"libraryItemId": "li-more", "id": "ep-more", "title": "Elsewhere",
         "publishedAt": published_at, "podcast": {"metadata": {"title": "More"}}},
    ]}));
    let more_podcast = ok_json(&serde_json::json!({"id": "li-more", "mediaType": "podcast",
        "media": {"metadata": {"title": "More"}}}));
    let (bridge, abs, proxy, _) = bridge_marking_through(move |request, _| {
        if request.starts_with(b"GET /api/libraries ") {
            Some(libraries)
        } else if request.starts_with(b"GET /api/libraries/lib-more/recent-episodes") {
            Some(more)
        } else if request.starts_with(b"GET /api/items/li-more?") {
            Some(more_podcast)
        } else {
            None
        }
    });
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let app = logged_in_behind(&device, &bridge, &proxy, &user).await;
        let elsewhere = HomeEntry {
            id: ItemId {
                library_item: "li-more".into(),
                episode: Some("ep-more".into()),
            },
            title: "Elsewhere".into(),
            author: None,
            podcast: Some("More".into()),
            duration: None,
            published_at: Some(published_at),
            progress: None,
        };
        assert_eq!(
            app.screen(),
            &home_listing(
                Vec::new(),
                vec![
                    home_episode(&abs, 2, None),
                    elsewhere,
                    home_episode(&abs, 1, None),
                    home_episode(&abs, 0, None),
                ]
            )
        );
    });
}

#[test]
fn a_session_ended_elsewhere_while_browsing_leads_to_login() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        app.open_library(podcasts(&abs)).await;
        app.open_entry(&seeded.podcast).await;
        assert!(matches!(app.screen(), Screen::Podcast { .. }));
        // Logged out on the Bridge, as from another device holding the session.
        bridge.api().logout(&session(&app)).await;

        app.filter_episodes(EpisodeFilter::All).await;

        assert!(
            matches!(
                app.screen(),
                Screen::Login {
                    notice: Some(Notice::Api(ApiError::SessionInvalid)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert!(!app.can_go_back());
    });
}

#[test]
fn a_filter_that_fails_keeps_the_episodes_shown() {
    let (bridge, abs, proxy, failing) = bridge_behind_proxy();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        let mut app = logged_in_behind(&device, &bridge, &proxy, &user).await;
        app.open_library(podcasts(&abs)).await;
        app.open_entry(&seeded.podcast).await;
        let Screen::Podcast { podcast, .. } = app.screen().clone() else {
            panic!("{:?}", app.screen());
        };

        *failing.lock().unwrap() = Some("GET /api/items/");
        app.filter_episodes(EpisodeFilter::Finished).await;

        assert_eq!(
            app.screen(),
            &Screen::Podcast {
                podcast,
                notice: Some(Notice::Api(ApiError::LibraryServerUnreachable)),
            }
        );
        assert!(app.session().is_some());
    });
}

/// The Item on screen.
fn shown_item(app: &App) -> &Item {
    match app.screen() {
        Screen::Item { item, .. } => item,
        screen => panic!("{screen:?}"),
    }
}

/// The podcast on screen, its episodes as listed.
fn shown_podcast(app: &App) -> &Podcast {
    match app.screen() {
        Screen::Podcast { podcast, .. } => podcast,
        screen => panic!("{screen:?}"),
    }
}

/// The titles of the episodes on screen, as listed.
fn shown_titles(app: &App) -> Vec<&str> {
    shown_podcast(app)
        .episodes
        .iter()
        .map(|episode| episode.title.as_str())
        .collect()
}

/// The Progress the Item screen shows, as the person reads it.
fn shown_progress(app: &App) -> String {
    i18n::item_facts(app.language(), shown_item(app))[0]
        .1
        .clone()
}

/// Back on the podcast's episodes after marking episodes on their Item screens, the list is
/// what the Bridge lists for that filter now, without a refresh; the Item screen shows the
/// new Progress at once.
#[test]
fn marking_an_episode_shows_on_the_item_and_in_the_episodes_under_each_filter() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        abs.set_progress(
            &user,
            &seeded.podcast,
            Some(&seeded.episodes[0]),
            120.0,
            false,
        )
        .await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        let session = session(&app);
        let listed_now = async |filter| {
            bridge
                .api()
                .podcast(&session, &seeded.podcast, filter)
                .await
        };
        app.open_library(podcasts(&abs)).await;
        app.open_podcast(&seeded.podcast).await;

        // Unfinished: Episode 2 leaves the list once Finished.
        app.open_episode(&seeded.episodes[1]).await;
        app.mark_finished(true).await;
        assert_eq!(
            shown_item(&app).progress,
            Some(Progress {
                current_time: 0.0,
                finished: true
            })
        );
        assert_eq!(
            texts_of(&mut app, shown_progress).await,
            ("Finished".to_owned(), "Beendet".to_owned())
        );
        assert_eq!(
            abs.progress(&user, &seeded.podcast, Some(&seeded.episodes[1]))
                .await,
            Some((0.0, true))
        );
        app.go_back();
        assert_eq!(
            shown_podcast(&app),
            &listed_now(EpisodeFilter::Unfinished).await
        );
        assert_eq!(shown_titles(&app), ["Episode 3", "Episode 1"]);

        // Finished: unfinished, it leaves the list.
        app.filter_episodes(EpisodeFilter::Finished).await;
        app.open_episode(&seeded.episodes[1]).await;
        app.mark_finished(false).await;
        app.go_back();
        assert_eq!(
            shown_podcast(&app),
            &listed_now(EpisodeFilter::Finished).await
        );
        assert!(shown_podcast(&app).episodes.is_empty());

        // All: the episode stays where it was, with its new Progress.
        app.filter_episodes(EpisodeFilter::All).await;
        app.open_episode(&seeded.episodes[0]).await;
        app.mark_finished(true).await;
        assert_eq!(
            shown_item(&app).progress,
            Some(Progress {
                current_time: 120.0,
                finished: true
            })
        );
        app.go_back();
        assert_eq!(shown_podcast(&app), &listed_now(EpisodeFilter::All).await);

        // Finished again: the newest episode comes back first, before the older one.
        abs.set_progress(&user, &seeded.podcast, Some(&seeded.episodes[2]), 0.0, true)
            .await;
        app.filter_episodes(EpisodeFilter::Finished).await;
        app.open_episode(&seeded.episodes[2]).await;
        app.mark_finished(false).await;
        app.mark_finished(true).await;
        app.go_back();
        assert_eq!(
            shown_podcast(&app),
            &listed_now(EpisodeFilter::Finished).await
        );
        assert_eq!(shown_titles(&app), ["Episode 3", "Episode 1"]);

        // An older episode goes back between a newer and an older one: Finished...
        app.open_episode(&seeded.episodes[1]).await;
        app.mark_finished(true).await;
        app.go_back();
        assert_eq!(
            shown_podcast(&app),
            &listed_now(EpisodeFilter::Finished).await
        );
        assert_eq!(shown_titles(&app), ["Episode 3", "Episode 2", "Episode 1"]);

        // ...and Unfinished.
        for episode in [&seeded.episodes[0], &seeded.episodes[2]] {
            abs.set_progress(&user, &seeded.podcast, Some(episode), 0.0, false)
                .await;
        }
        app.filter_episodes(EpisodeFilter::Unfinished).await;
        assert_eq!(shown_titles(&app), ["Episode 3", "Episode 1"]);
        app.open_episode(&seeded.episodes[1]).await;
        app.mark_finished(false).await;
        app.go_back();
        assert_eq!(
            shown_podcast(&app),
            &listed_now(EpisodeFilter::Unfinished).await
        );
        assert_eq!(shown_titles(&app), ["Episode 3", "Episode 2", "Episode 1"]);
    });
}

/// An audiobook marked Finished keeps its position; marked unfinished, Audiobookshelf sets it
/// back to the start, which the Item screen shows.
#[test]
fn marking_an_audiobook_finished_and_unfinished_shows_on_its_item_screen() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        abs.set_progress(&user, &seeded.long_book, None, 600.0, false)
            .await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        app.open_library(audiobooks(&abs)).await;
        app.open_entry(&seeded.long_book).await;

        app.mark_finished(true).await;
        assert_eq!(app.screen().notice(), None);
        assert_eq!(
            texts_of(&mut app, shown_progress).await,
            ("Finished".to_owned(), "Beendet".to_owned())
        );
        assert_eq!(
            abs.progress(&user, &seeded.long_book, None).await,
            Some((600.0, true))
        );

        app.mark_finished(false).await;
        assert_eq!(
            texts_of(&mut app, shown_progress).await,
            ("Not started".to_owned(), "Nicht begonnen".to_owned())
        );
        assert_eq!(
            abs.progress(&user, &seeded.long_book, None).await,
            Some((0.0, false))
        );

        app.go_back();
        app.go_back();
        // Home, read again after the marks: the book, listed before them, is back at the start
        // and no longer in progress.
        assert_eq!(app.screen(), &fresh_home(&abs, None));
    });
}

/// A mark the Library Server doesn't take leaves the Item screen as the Library Server holds
/// it, saying why; the episodes to go back to stay as listed.
#[test]
fn a_mark_that_fails_keeps_the_item_shown_and_says_why() {
    let (bridge, abs, proxy, failing) = bridge_behind_proxy();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        let mut app = logged_in_behind(&device, &bridge, &proxy, &user).await;
        app.open_library(podcasts(&abs)).await;
        app.open_entry(&seeded.podcast).await;
        let podcast = shown_podcast(&app).clone();
        app.open_episode(&seeded.episodes[0]).await;
        let item = shown_item(&app).clone();

        *failing.lock().unwrap() = Some("PATCH /api/me/progress/");
        app.mark_finished(true).await;

        assert_eq!(
            app.screen(),
            &Screen::Item {
                item,
                notice: Some(Notice::Api(ApiError::LibraryServerUnreachable)),
            }
        );
        assert_eq!(
            notice_texts(&mut app).await,
            both(Text::ErrorLibraryServerUnreachable)
        );
        assert_eq!(
            abs.progress(&user, &seeded.podcast, Some(&seeded.episodes[0]))
                .await,
            None
        );
        app.go_back();
        assert_eq!(
            app.screen(),
            &Screen::Podcast {
                podcast,
                notice: None
            }
        );
    });
}

/// A Bridge whose Library Server "Home" is the shared Audiobookshelf behind a proxy that
/// answers a request with `answer(request, patched)` if that is some, else passes it on;
/// `patched` tells whether a `PATCH` (a mark) reached it before. The proxy's log too.
fn bridge_marking_through(
    answer: impl Fn(&[u8], bool) -> Option<&'static [u8]> + Send + Sync + 'static,
) -> (TestBridge, Arc<Audiobookshelf>, String, ProxyLog) {
    let abs = Audiobookshelf::shared();
    let patched = AtomicBool::new(false);
    let (proxy, log) = proxy_answering(abs.address(), move |_, request| {
        let answered = answer(request, patched.load(Ordering::SeqCst));
        if request.starts_with(b"PATCH ") {
            patched.store(true, Ordering::SeqCst);
        }
        answered
    });
    let bridge = TestBridge::start(&named_library_server_toml(&proxy, "Home"));
    (bridge, abs, proxy, log)
}

/// Logs in as a new user on `bridge`'s Library Server `proxy` and opens Episode 2 from the
/// podcast's episodes under `filter`.
async fn on_episode_2(
    device: &Device,
    bridge: &TestBridge,
    abs: &Audiobookshelf,
    proxy: &str,
    filter: EpisodeFilter,
) -> (App, AbsUser) {
    let user = abs.new_user().await;
    let mut app = logged_in_behind(device, bridge, proxy, &user).await;
    app.open_library(podcasts(abs)).await;
    app.open_entry(&abs.seeded().podcast).await;
    app.filter_episodes(filter).await;
    app.open_episode(&abs.seeded().episodes[1]).await;
    (app, user)
}

/// A mark the Library Server takes, whose Progress the Bridge then can't read back: the
/// screen says why, and shows the Item, the podcast's episodes (under the filter they were
/// listed by) and Home as the Library Server now holds them, the write included.
#[test]
fn a_mark_that_lands_but_cant_be_read_back_shows_what_the_library_server_holds() {
    // Fails the first `GET /api/me` after the mark: the Bridge's readback.
    let read_back = Arc::new(AtomicBool::new(false));
    let (bridge, abs, proxy, _) = bridge_marking_through({
        let read_back = Arc::clone(&read_back);
        move |request, patched| {
            (patched
                && request.starts_with(b"GET /api/me ")
                && !read_back.swap(true, Ordering::SeqCst))
            .then_some(UNAVAILABLE)
        }
    });
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let (mut app, user) =
            on_episode_2(&device, &bridge, &abs, &proxy, EpisodeFilter::Finished).await;
        let session = session(&app);

        app.mark_finished(true).await;

        assert!(
            read_back.load(Ordering::SeqCst),
            "the readback did not fail"
        );
        assert_eq!(
            abs.progress(&user, &seeded.podcast, Some(&seeded.episodes[1]))
                .await,
            Some((0.0, true))
        );
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::LibraryServerUnreachable))
        );
        assert_eq!(
            shown_item(&app).progress,
            Some(Progress {
                current_time: 0.0,
                finished: true
            })
        );
        app.go_back();
        assert_eq!(
            shown_podcast(&app),
            &bridge
                .api()
                .podcast(&session, &seeded.podcast, EpisodeFilter::Finished)
                .await
        );
        assert_eq!(shown_titles(&app), ["Episode 2"]);
        app.go_back();
        app.go_back();
        assert_eq!(
            app.screen(),
            &home_listing(
                Vec::new(),
                vec![home_episode(&abs, 2, None), home_episode(&abs, 0, None)]
            )
        );
        assert!(app.session().is_some());
    });
}

/// When reading again after such a mark fails too, the screens stay as shown, the podcast's
/// episodes aren't asked for, and the screen says why.
#[test]
fn a_mark_whose_reading_again_fails_keeps_the_screens_shown() {
    let (bridge, abs, proxy, log) = bridge_marking_through(|request, patched| {
        (patched && request.starts_with(b"GET /api/me ")).then_some(UNAVAILABLE)
    });
    let device = Device::new();
    run(async || {
        let (mut app, _) =
            on_episode_2(&device, &bridge, &abs, &proxy, EpisodeFilter::Unfinished).await;
        let item = shown_item(&app).clone();
        log.lock().unwrap().clear();

        app.mark_finished(true).await;

        assert_eq!(
            app.screen(),
            &Screen::Item {
                item,
                notice: Some(Notice::Api(ApiError::LibraryServerUnreachable)),
            }
        );
        // The mark's own fetch, and the Item's once again; not the podcast's.
        assert_eq!(requests(&log, "GET /api/items/"), 2);
        app.go_back();
        assert_eq!(shown_titles(&app), ["Episode 3", "Episode 2", "Episode 1"]);
        assert!(app.session().is_some());
    });
}

/// A mark the App gives up waiting for is not followed by reading again, and the controls are
/// free again once the call timeout is over; the screen stays as shown and says why.
#[test]
fn a_mark_the_app_gives_up_on_keeps_the_item_shown_without_reading_again() {
    let (bridge, abs, proxy, log) = bridge_marking_through(|request, _| {
        if request.starts_with(b"PATCH ") {
            std::thread::sleep(Duration::from_secs(3));
        }
        None
    });
    let device = Device::new();
    run(async || {
        let (app, _) =
            on_episode_2(&device, &bridge, &abs, &proxy, EpisodeFilter::Unfinished).await;
        let mut app = app.with_call_timeout(SHORT_CALL_TIMEOUT);
        let item = shown_item(&app).clone();
        log.lock().unwrap().clear();

        within(Duration::from_secs(2), app.mark_finished(true)).await;

        assert_eq!(
            app.screen(),
            &Screen::Item {
                item,
                notice: Some(Notice::Api(ApiError::BridgeUnreachable)),
            }
        );
        // The Bridge goes on to write after the App gave up; once its PATCH reached the
        // proxy, the mark's own fetch is the only one: nothing was read again.
        within(Duration::from_secs(10), async {
            while requests(&log, "PATCH ") == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert_eq!(requests(&log, "PATCH "), 1);
        assert_eq!(requests(&log, "GET /api/items/"), 1);
    });
}

/// When reading again after a mark that couldn't be read back finds the key rejected, the
/// session ends: Login says so, and nothing of it stays on the device.
#[test]
fn a_mark_whose_reading_again_ends_the_session_leads_to_login() {
    // After the mark: the read-back fails, then the reading again finds the key rejected.
    let read_back = AtomicBool::new(false);
    let (bridge, abs, proxy, _) = bridge_marking_through(move |request, patched| {
        if !patched || !request.starts_with(b"GET /api/me ") {
            return None;
        }
        Some(if read_back.swap(true, Ordering::SeqCst) {
            UNAUTHORIZED
        } else {
            UNAVAILABLE
        })
    });
    let device = Device::new();
    run(async || {
        let (mut app, _) =
            on_episode_2(&device, &bridge, &abs, &proxy, EpisodeFilter::Unfinished).await;

        app.mark_finished(true).await;

        assert!(
            matches!(
                app.screen(),
                Screen::Login {
                    notice: Some(Notice::Api(ApiError::ApiKeyRejected)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert!(!app.can_go_back());
        assert_eq!(device.launch().await.session(), None);
    });
}

/// A mark the Bridge answers `not_found` (nothing written) is not followed by reading again.
#[test]
fn a_mark_not_found_keeps_the_item_shown_without_reading_again() {
    let armed = Arc::new(AtomicBool::new(false));
    let (bridge, abs, proxy, log) = bridge_marking_through({
        let armed = Arc::clone(&armed);
        move |request, _| {
            (armed.load(Ordering::SeqCst) && request.starts_with(b"GET /api/items/"))
                .then_some(NOT_FOUND)
        }
    });
    let device = Device::new();
    run(async || {
        let (mut app, user) =
            on_episode_2(&device, &bridge, &abs, &proxy, EpisodeFilter::Unfinished).await;
        let item = shown_item(&app).clone();
        log.lock().unwrap().clear();
        armed.store(true, Ordering::SeqCst);

        app.mark_finished(true).await;

        assert_eq!(
            app.screen(),
            &Screen::Item {
                item,
                notice: Some(Notice::Api(ApiError::NotFound)),
            }
        );
        assert_eq!(requests(&log, "GET /api/items/"), 1);
        assert_eq!(requests(&log, "PATCH "), 0);
        let seeded = abs.seeded();
        assert_eq!(
            abs.progress(&user, &seeded.podcast, Some(&seeded.episodes[1]))
                .await,
            None
        );
    });
}

#[test]
fn a_session_ended_elsewhere_leads_from_marking_to_login() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        app.open_library(audiobooks(&abs)).await;
        app.open_entry(&seeded.long_book).await;
        bridge.api().logout(&session(&app)).await;

        app.mark_finished(true).await;

        assert!(
            matches!(
                app.screen(),
                Screen::Login {
                    notice: Some(Notice::Api(ApiError::SessionInvalid)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert_eq!(abs.progress(&user, &seeded.long_book, None).await, None);
    });
}

#[test]
fn the_groups_screen_shows_each_group_and_what_it_plays() {
    let (household, clock) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let bath = household.add_player("Bath");
    household.join(&bath, &kitchen);
    let office = household.add_player("Office");
    household.add_bonded(&office);
    household.play(
        &kitchen,
        FakeTrack::new("Moby Dick", Duration::from_secs(600)).by("Herman Melville"),
    );
    clock.advance(Duration::from_secs(90));
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;

        app.open_groups().await;
        let member = |player: &PlayerId, name: &str| GroupMember {
            id: player.uuid().to_owned(),
            name: name.to_owned(),
        };
        let groups = vec![
            Group {
                id: kitchen.uuid().to_owned(),
                name: "Kitchen".into(),
                members: vec![member(&kitchen, "Kitchen"), member(&bath, "Bath")],
                state: Some(TransportState::Playing),
                now_playing: Some(NowPlaying {
                    title: Some("Moby Dick".into()),
                    creator: Some("Herman Melville".into()),
                    position: Some(90.0),
                    duration: Some(600.0),
                }),
                volume: Some(sonos_fake::DEFAULT_VOLUME),
                handoff: None,
            },
            Group {
                id: office.uuid().to_owned(),
                name: "Office".into(),
                members: vec![member(&office, "Office")],
                state: Some(TransportState::Stopped),
                now_playing: None,
                volume: Some(sonos_fake::DEFAULT_VOLUME),
                handoff: None,
            },
        ];
        assert_eq!(
            app.screen(),
            &Screen::Groups {
                groups: groups.clone(),
                notice: None
            }
        );
        assert!(!app.can_go_back());
        let playback = |app: &App| {
            groups
                .iter()
                .map(|group| i18n::group_playback(app.language(), group))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts_of(&mut app, playback).await,
            (
                vec![
                    "Playing · Moby Dick · Herman Melville".to_owned(),
                    "Stopped".to_owned()
                ],
                vec![
                    "Spielt · Moby Dick · Herman Melville".to_owned(),
                    "Gestoppt".to_owned()
                ],
            )
        );

        // Refreshing shows what changed in Sonos since.
        household.pause(&kitchen);
        household.leave(&bath);
        app.open_groups().await;
        let Screen::Groups {
            groups,
            notice: None,
        } = app.screen()
        else {
            panic!("{:?}", app.screen());
        };
        let shown: Vec<_> = groups
            .iter()
            .map(|group| (group.name.as_str(), group.state))
            .collect();
        assert_eq!(
            shown,
            [
                ("Bath", Some(TransportState::Stopped)),
                ("Kitchen", Some(TransportState::Paused)),
                ("Office", Some(TransportState::Stopped)),
            ]
        );

        app.open_home().await;
        assert_eq!(app.screen(), &fresh_home(&abs, None));
    });
}

#[test]
fn every_playback_state_reads_as_such_in_english_and_german() {
    let (household, _) = Household::with_manual_clock();
    let bath = household.add_player("Bath");
    household.set_transport_state(&bath, "TRANSITIONING");
    let den = household.add_player("Den");
    household.set_fault(&den, Fault::Garbage);
    let kitchen = household.add_player("Kitchen");
    household.play(
        &kitchen,
        FakeTrack::new("Moby Dick", Duration::from_secs(600)),
    );
    household.pause(&kitchen);
    let office = household.add_player("Office");
    household.set_transport_state(&office, "RECORDING");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;

        app.open_groups().await;
        let playback = |app: &App| {
            let Screen::Groups { groups, .. } = app.screen() else {
                panic!("{:?}", app.screen());
            };
            groups
                .iter()
                .map(|group| i18n::group_playback(app.language(), group))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            texts_of(&mut app, playback).await,
            (
                vec![
                    "Starting…".to_owned(),
                    "Not answering".to_owned(),
                    "Paused · Moby Dick".to_owned(),
                    "Unknown state".to_owned(),
                ],
                vec![
                    "Startet…".to_owned(),
                    "Antwortet nicht".to_owned(),
                    "Pausiert · Moby Dick".to_owned(),
                    "Unbekannter Zustand".to_owned(),
                ],
            )
        );
    });
}

#[test]
fn the_groups_screen_is_empty_without_sonos_players() {
    let (household, _) = Household::with_manual_clock();
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;

        app.open_groups().await;
        assert_eq!(
            app.screen(),
            &Screen::Groups {
                groups: Vec::new(),
                notice: None
            }
        );
    });
}

#[test]
fn groups_that_cannot_be_listed_are_explained_and_listed_on_refresh() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    household.set_fault(&kitchen, Fault::Garbage);
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;

        app.open_groups().await;
        assert_eq!(
            app.screen(),
            &Screen::Groups {
                groups: Vec::new(),
                notice: Some(Notice::Api(ApiError::SonosUnreachable)),
            }
        );
        assert_eq!(
            notice_texts(&mut app).await,
            both(Text::ErrorSonosUnreachable)
        );
        assert!(app.session().is_some());

        household.set_fault(&kitchen, Fault::None);
        app.open_groups().await;
        assert!(
            matches!(app.screen(), Screen::Groups { groups, notice: None } if groups.len() == 1),
            "{:?}",
            app.screen()
        );
    });
}

#[test]
fn a_session_ended_elsewhere_leads_from_the_groups_to_login() {
    let (household, _) = Household::with_manual_clock();
    household.add_player("Kitchen");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        bridge.api().logout(&session(&app)).await;

        app.open_groups().await;

        assert!(
            matches!(
                app.screen(),
                Screen::Login {
                    notice: Some(Notice::Api(ApiError::SessionInvalid)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
    });
}

/// Opens episode `n` (0-based) of the seeded podcast through its Library from Home; its Item
/// screen offers "Play on…" for its playable audio.
async fn open_episode(app: &mut App, abs: &Audiobookshelf, n: usize) {
    let seeded = abs.seeded();
    app.open_library(podcasts(abs)).await;
    app.open_podcast(&seeded.podcast).await;
    app.open_episode(&seeded.episodes[n]).await;
    assert!(
        matches!(app.screen(), Screen::Item { notice: None, .. }),
        "{:?}",
        app.screen()
    );
    assert!(app.can_play_on());
}

/// The names of the Groups the picker lists.
fn picker_names(app: &App) -> Vec<String> {
    let Screen::PlayOn { groups, .. } = app.screen() else {
        panic!("{:?}", app.screen());
    };
    groups.iter().map(|group| group.name.clone()).collect()
}

#[test]
fn play_on_lists_every_group_and_plays_the_episode_on_the_one_chosen() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let bath = household.add_player("Bath");
    household.join(&bath, &kitchen);
    let office = household.add_player("Office");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        open_episode(&mut app, &abs, 0).await;
        let Screen::Item { item, .. } = app.screen().clone() else {
            unreachable!()
        };

        app.open_play_on().await;
        assert_eq!(picker_names(&app), ["Kitchen", "Office"]);

        app.play_on(office.uuid()).await;
        assert_eq!(
            app.screen(),
            &Screen::Item {
                item: item.clone(),
                notice: Some(Notice::PlayingOn("Office".into())),
            }
        );
        assert_eq!(
            notice_texts(&mut app).await,
            (
                "Playing on Office".to_owned(),
                "Spielt auf Office".to_owned()
            )
        );

        // Office plays the episode from the Bridge; Kitchen's Group is untouched.
        assert_eq!(household.transport_state(&office), "PLAYING");
        let url = household.uri(&office).expect("Office was given a URL");
        assert!(
            url.starts_with(&format!("{}/stream/", bridge.url())),
            "{url}"
        );
        assert_eq!(household.fetched(&office).await.status, Some(206));
        assert_eq!(household.uri(&kitchen), None);
        let handoffs = bridge.api().handoffs(&session(&app)).await;
        assert_eq!(handoffs.len(), 1);
        assert_eq!(
            (handoffs[0].group.as_str(), &handoffs[0].item),
            (office.uuid(), &item.id)
        );

        // Back leads to where the Item was opened from, not to the picker.
        app.go_back();
        assert!(
            matches!(app.screen(), Screen::Podcast { .. }),
            "{:?}",
            app.screen()
        );
    });
}

/// Whether the picker shown starts the Item from its beginning.
fn picker_from_start(app: &App) -> bool {
    let Screen::PlayOn { from_start, .. } = app.screen() else {
        panic!("{:?}", app.screen());
    };
    *from_start
}

#[test]
fn play_on_starts_at_the_progress_and_play_from_start_at_0() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let office = household.add_player("Office");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let seeded = abs.seeded();
        let user = abs.new_user().await;
        abs.set_progress(
            &user,
            &seeded.podcast,
            Some(&seeded.episodes[1]),
            754.6,
            false,
        )
        .await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        open_episode(&mut app, &abs, 1).await;
        assert!(app.can_play_on());

        // "Play from start", then Kitchen: it plays from 0, sent no seek.
        app.open_play_from_start().await;
        assert!(picker_from_start(&app));
        assert_eq!(picker_names(&app), ["Kitchen", "Office"]);
        app.play_on(kitchen.uuid()).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::PlayingOn("Kitchen".into()))
        );
        assert_eq!(household.transport_state(&kitchen), "PLAYING");
        assert_eq!(household.position(&kitchen), Duration::ZERO);
        // Only the seek to its one file, none into it.
        let sought = household.sought(&kitchen);
        assert_eq!(sought, [sonos_fake::Seek::new("TRACK_NR", "1")]);

        // "Play on…" on the same Item, then Office: at the Progress, in whole seconds.
        app.open_play_on().await;
        assert!(!picker_from_start(&app));
        app.play_on(office.uuid()).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::PlayingOn("Office".into()))
        );
        assert_eq!(household.position(&office), Duration::from_secs(754));

        // Back from a "Play from start" picker, "Play on…" starts at the Progress.
        app.open_play_from_start().await;
        app.go_back();
        app.open_play_on().await;
        assert!(!picker_from_start(&app));
        app.play_on(kitchen.uuid()).await;
        assert_eq!(household.position(&kitchen), Duration::from_secs(754));
    });
}

#[test]
fn choosing_a_busy_group_plays_there_at_once() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let office = household.add_player("Office");
    household.play(
        &office,
        FakeTrack::new("Morning Radio", Duration::from_secs(3600)),
    );
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        open_episode(&mut app, &abs, 0).await;
        app.open_play_on().await;
        app.play_on(kitchen.uuid()).await;
        let replaced = household.uri(&kitchen).expect("Kitchen was given a URL");
        app.go_back();
        open_episode(&mut app, &abs, 1).await;
        let item = shown_item(&app).clone();

        // Office plays another source, Kitchen a Handoff: one choice each starts the Item,
        // with nothing to confirm.
        for (group, name) in [(&office, "Office"), (&kitchen, "Kitchen")] {
            app.open_play_on().await;
            app.play_on(group.uuid()).await;
            assert_eq!(
                app.screen(),
                &Screen::Item {
                    item: item.clone(),
                    notice: Some(Notice::PlayingOn(name.into())),
                }
            );
            assert_eq!(household.transport_state(group), "PLAYING");
            let url = household.uri(group).expect("a URL");
            assert!(
                url.starts_with(&format!("{}/stream/", bridge.url())),
                "{url}"
            );
        }
        assert_ne!(household.uri(&kitchen), Some(replaced));
        let mut handoffs = bridge.api().handoffs(&session(&app)).await;
        handoffs.sort_by(|a, b| a.group.cmp(&b.group));
        let mut expected = [(kitchen.uuid(), &item.id), (office.uuid(), &item.id)];
        expected.sort_unstable_by_key(|(group, _)| *group);
        let listed: Vec<_> = handoffs
            .iter()
            .map(|h| (h.group.as_str(), &h.item))
            .collect();
        assert_eq!(listed, expected);
    });
}

#[test]
fn a_start_that_fails_is_explained_on_the_picker() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    household.set_fault(&kitchen, Fault::RefusePlayback);
    let office = household.add_player("Office");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        open_episode(&mut app, &abs, 1).await;
        app.open_play_on().await;

        app.play_on(kitchen.uuid()).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::GroupFailed))
        );
        assert_eq!(notice_texts(&mut app).await, both(Text::ErrorGroupFailed));

        // A Group unplugged since the list was shown is gone; the picker lists the Groups
        // afresh, keeping the notice.
        household.remove(&office);
        app.play_on(office.uuid()).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::GroupNotFound))
        );
        assert_eq!(notice_texts(&mut app).await, both(Text::ErrorGroupNotFound));
        assert_eq!(picker_names(&app), ["Kitchen"]);
        assert_eq!(bridge.api().handoffs(&session(&app)).await, []);
    });
}

#[test]
fn an_item_in_several_files_is_offered_and_plays_on_a_group() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        app.open_library(audiobooks(&abs)).await;
        app.open_entry(&abs.seeded().long_book).await;
        let Screen::Item { item, .. } = app.screen() else {
            panic!("{:?}", app.screen());
        };
        assert_eq!(item.audio_files.len(), 3);
        assert!(app.can_play_on());

        app.open_play_on().await;
        app.play_on(kitchen.uuid()).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::PlayingOn("Kitchen".to_owned()))
        );
        // Kitchen plays its three files as its queue.
        assert_eq!(household.queue(&kitchen).len(), 3);
        assert_eq!(household.transport_state(&kitchen), "PLAYING");
        assert_eq!(bridge.api().handoffs(&session(&app)).await.len(), 1);
    });
}

#[test]
fn a_mixed_format_book_explains_why_it_cannot_play_on_a_group() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let mixed = abs.mixed_format_book().await;
        let user = abs.new_user_seeing(&[&mixed.library]).await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        app.open_library(Library {
            id: mixed.library,
            name: "Mixed".into(),
            kind: LibraryKind::Audiobooks,
        })
        .await;
        app.open_entry(&mixed.book).await;
        app.open_play_on().await;
        app.play_on(kitchen.uuid()).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::ItemNotPlayable))
        );
        assert_eq!(
            notice_texts(&mut app).await,
            both(Text::ErrorItemNotPlayable)
        );
        assert_eq!(bridge.api().handoffs(&session(&app)).await, []);
    });
}

#[test]
fn a_session_ended_elsewhere_leads_from_play_on_to_login() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        open_episode(&mut app, &abs, 0).await;
        app.open_play_on().await;
        bridge.api().logout(&session(&app)).await;

        app.play_on(kitchen.uuid()).await;

        assert!(
            matches!(
                app.screen(),
                Screen::Login {
                    notice: Some(Notice::Api(ApiError::SessionInvalid)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.session(), None);
        assert_eq!(household.uri(&kitchen), None);
    });
}

#[test]
fn a_group_gone_whose_groups_cant_be_listed_afresh_says_why() {
    let (household, _) = Household::with_manual_clock();
    household.add_player("Kitchen");
    let office = household.add_player("Office");
    let (bridge, abs) = bridge_with_household(&household);
    // In front of the Bridge: the first Groups listing (the picker's) passes, later ones get
    // 503, as from a reverse proxy whose Bridge just went away.
    let listings = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let target = bridge.url().strip_prefix("http://").unwrap().to_owned();
    let (proxy, _) = proxy(&target, move |_, request| {
        request.starts_with(b"GET /api/groups") && listings.fetch_add(1, Ordering::SeqCst) > 0
    });
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = device.launch().await;
        app.submit_bridge_url(&proxy).await;
        app.log_in(abs.base_url(), ApiKey::new(&user.api_key.key))
            .await;
        open_episode(&mut app, &abs, 0).await;
        app.open_play_on().await;
        assert_eq!(picker_names(&app), ["Kitchen", "Office"]);

        household.remove(&office);
        app.play_on(office.uuid()).await;

        // Why the Groups couldn't be listed, on the picker as it was.
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::BridgeUnreachable))
        );
        assert_eq!(picker_names(&app), ["Kitchen", "Office"]);
        assert!(app.session().is_some());
    });
}

/// The Groups the Groups screen lists.
fn shown_groups(app: &App) -> &[Group] {
    let Screen::Groups { groups, .. } = app.screen() else {
        panic!("{:?}", app.screen());
    };
    groups
}

/// The Group named `name` on the Groups screen.
fn shown_group<'a>(app: &'a App, name: &str) -> &'a Group {
    let groups = shown_groups(app);
    let group = groups.iter().find(|group| group.name == name);
    group.unwrap_or_else(|| panic!("no Group {name}: {groups:?}"))
}

/// Where the Group named `name` is on the Groups screen: its state and position.
fn shown_playback(app: &App, name: &str) -> (Option<TransportState>, Option<f64>) {
    let group = shown_group(app, name);
    let position = group.now_playing.as_ref().and_then(|track| track.position);
    (group.state, position)
}

/// Logs `other` in on `bridge` and starts episode `n` of the seeded podcast as them on
/// `group`'s Group; returns the episode.
async fn started_by(
    bridge: &TestBridge,
    abs: &Audiobookshelf,
    other: &AbsUser,
    n: usize,
    group: &PlayerId,
) -> ItemId {
    let session = bridge.api().login(abs.base_url(), &other.api_key.key).await;
    let seeded = abs.seeded();
    let episode = ItemId {
        library_item: seeded.podcast.clone(),
        episode: Some(seeded.episodes[n].clone()),
    };
    bridge
        .api()
        .start_handoff(&session, &episode, group.uuid())
        .await;
    episode
}

#[test]
fn the_groups_screen_controls_a_handoff_another_member_started() {
    let (household, clock) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let office = household.add_player("Office");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let (alice, bob) = (abs.new_user().await, abs.new_user().await);
        let episode = started_by(&bridge, &abs, &alice, 0, &kitchen).await;
        clock.advance(Duration::from_secs(120));
        let mut app = logged_in(&device, &bridge, &abs, &bob).await;
        app.open_groups().await;
        // Kitchen offers the controls of Alice's Handoff; Office has none.
        let handoff = shown_group(&app, "Kitchen")
            .handoff
            .clone()
            .expect("a Handoff");
        assert_eq!(handoff.started_by.user_id, alice.id);
        assert_eq!(shown_group(&app, "Office").handoff, None);

        app.pause_group(kitchen.uuid()).await;
        assert_eq!(
            shown_playback(&app, "Kitchen"),
            (Some(TransportState::Paused), Some(120.0))
        );
        assert_eq!(app.screen().notice(), None);
        assert_eq!(household.transport_state(&kitchen), "PAUSED_PLAYBACK");
        // The Library Server holds Alice's Progress, none of Bob's.
        let progress = async |user: &AbsUser| {
            let at = abs.progress(user, &episode.library_item, episode.episode.as_deref());
            at.await.map(|(current_time, _)| current_time)
        };
        assert_eq!(progress(&alice).await, Some(120.0));
        assert_eq!(progress(&bob).await, None);
        // The row tells where it paused, in an Item the Library Server says is 10 min long.
        assert_eq!(
            i18n::group_position(shown_group(&app, "Kitchen")).as_deref(),
            Some("2:00 / 10:00")
        );

        app.resume_group(kitchen.uuid()).await;
        assert_eq!(
            shown_playback(&app, "Kitchen"),
            (Some(TransportState::Playing), Some(120.0))
        );
        app.skip_group(kitchen.uuid(), Skip::Forward30).await;
        assert_eq!(
            shown_playback(&app, "Kitchen"),
            (Some(TransportState::Playing), Some(150.0))
        );
        app.skip_group(kitchen.uuid(), Skip::Back15).await;
        assert_eq!(
            shown_playback(&app, "Kitchen"),
            (Some(TransportState::Playing), Some(135.0))
        );
        assert_eq!(household.position(&kitchen), Duration::from_secs(135));
        assert_eq!(progress(&alice).await, Some(135.0));
        assert_eq!(household.uri(&office), None);

        // Refreshing shows the same.
        app.open_groups().await;
        assert_eq!(
            shown_playback(&app, "Kitchen"),
            (Some(TransportState::Playing), Some(135.0))
        );
    });
}

#[test]
fn the_groups_screen_moves_an_audiobooks_handoff_by_chapter() {
    let (household, clock) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    household.set_queue_lengths(&kitchen, &[2400, 1800, 120].map(Duration::from_secs));
    let office = household.add_player("Office");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let (alice, bob) = (abs.new_user().await, abs.new_user().await);
        let book = ItemId {
            library_item: abs.seeded().long_book.clone(),
            episode: None,
        };
        let session = bridge.api().login(abs.base_url(), &alice.api_key.key).await;
        bridge
            .api()
            .start_handoff(&session, &book, kitchen.uuid())
            .await;
        started_by(&bridge, &abs, &alice, 0, &office).await;
        clock.advance(Duration::from_secs(10));
        let mut app = logged_in(&device, &bridge, &abs, &bob).await;
        app.open_groups().await;
        // Chapters are offered for the audiobook's Handoff, not for the episode's.
        assert!(app::flow::offers_chapters(shown_group(&app, "Kitchen")));
        assert!(!app::flow::offers_chapters(shown_group(&app, "Office")));

        // The next chapter is the second file's start.
        app.skip_group(kitchen.uuid(), Skip::NextChapter).await;
        assert_eq!(app.screen().notice(), None);
        assert_eq!(
            shown_playback(&app, "Kitchen"),
            (Some(TransportState::Playing), Some(2400.0))
        );
        assert_eq!(household.track_number(&kitchen), Some(2));
        assert_eq!(household.position(&kitchen), Duration::ZERO);
        let progress = abs.progress(&alice, &book.library_item, None).await;
        assert_eq!(progress, Some((2400.0, false)));

        // Back at its start, the previous chapter is the first.
        app.skip_group(kitchen.uuid(), Skip::PreviousChapter).await;
        assert_eq!(
            shown_playback(&app, "Kitchen"),
            (Some(TransportState::Playing), Some(0.0))
        );
        assert_eq!(household.track_number(&kitchen), Some(1));

        assert_eq!(
            (
                both(Text::GroupPreviousChapter),
                both(Text::GroupNextChapter)
            ),
            (
                (
                    "Previous chapter".to_owned(),
                    "Vorheriges Kapitel".to_owned()
                ),
                ("Next chapter".to_owned(), "Nächstes Kapitel".to_owned())
            )
        );
    });
}

#[test]
fn the_volume_steps_on_any_group_and_reads_in_english_and_german() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    household.set_volume(&kitchen, 98);
    let office = household.add_player("Office");
    household.set_volume(&office, 3);
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        app.open_groups().await;
        let volume = |app: &App, name: &str| shown_group(app, name).volume;
        assert_eq!(
            (volume(&app, "Kitchen"), volume(&app, "Office")),
            (Some(98), Some(3))
        );

        // Neither Group has a Handoff; steps stop at 100 and 0.
        app.set_group_volume(kitchen.uuid(), app::flow::volume_step(98, true))
            .await;
        app.set_group_volume(office.uuid(), app::flow::volume_step(3, false))
            .await;
        assert_eq!(
            (volume(&app, "Kitchen"), volume(&app, "Office")),
            (Some(100), Some(0))
        );
        assert_eq!(
            (household.volume(&kitchen), household.volume(&office)),
            (100, 0)
        );
        assert_eq!(app.screen().notice(), None);
        assert_eq!(
            texts_of(&mut app, |app| i18n::group_volume(app.language(), 35)).await,
            ("Volume 35".to_owned(), "Lautstärke 35".to_owned())
        );
    });
}

#[test]
fn a_control_on_a_group_gone_or_without_its_handoff_lists_the_groups_afresh() {
    let (household, clock) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let office = household.add_player("Office");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        started_by(&bridge, &abs, &user, 0, &kitchen).await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        app.open_groups().await;

        // Something else plays on Kitchen since, from the Sonos app.
        household.play(&kitchen, FakeTrack::new("Radio", Duration::from_secs(3600)));
        clock.advance(Duration::from_secs(5));
        app.pause_group(kitchen.uuid()).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::NoHandoff))
        );
        assert_eq!(notice_texts(&mut app).await, both(Text::ErrorNoHandoff));
        assert_eq!(household.transport_state(&kitchen), "PLAYING");
        // Listed afresh: Kitchen plays the radio now.
        let radio = shown_group(&app, "Kitchen").now_playing.clone();
        assert_eq!(
            radio.and_then(|track| track.title).as_deref(),
            Some("Radio")
        );

        // Office is unplugged since.
        household.remove(&office);
        app.set_group_volume(office.uuid(), 50).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::GroupNotFound))
        );
        let names: Vec<&str> = shown_groups(&app)
            .iter()
            .map(|group| group.name.as_str())
            .collect();
        assert_eq!(names, ["Kitchen"]);
    });
}

#[test]
fn a_group_that_refuses_a_control_says_so_and_keeps_its_row() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        started_by(&bridge, &abs, &user, 1, &kitchen).await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        app.open_groups().await;
        let shown = shown_groups(&app).to_vec();
        household.set_fault(&kitchen, Fault::RefuseControl);

        app.skip_group(kitchen.uuid(), Skip::Forward30).await;
        assert_eq!(
            app.screen(),
            &Screen::Groups {
                groups: shown,
                notice: Some(Notice::Api(ApiError::GroupFailed)),
            }
        );
        assert_eq!(notice_texts(&mut app).await, both(Text::ErrorGroupFailed));

        // The next control that works clears the notice.
        household.set_fault(&kitchen, Fault::None);
        app.pause_group(kitchen.uuid()).await;
        assert_eq!(app.screen().notice(), None);
        assert_eq!(
            shown_playback(&app, "Kitchen").0,
            Some(TransportState::Paused)
        );
    });
}

#[test]
fn a_session_ended_elsewhere_leads_from_a_group_control_to_login() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let (bridge, abs) = bridge_with_household(&household);
    let device = Device::new();
    run(async || {
        let user = abs.new_user().await;
        started_by(&bridge, &abs, &user, 0, &kitchen).await;
        let mut app = logged_in(&device, &bridge, &abs, &user).await;
        app.open_groups().await;
        bridge.api().logout(&session(&app)).await;

        app.pause_group(kitchen.uuid()).await;

        assert!(
            matches!(
                app.screen(),
                Screen::Login {
                    notice: Some(Notice::Api(ApiError::SessionInvalid)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(household.transport_state(&kitchen), "PLAYING");
    });
}

/// A [`LocalPlayer`] standing in for AVPlayer: what it was asked, and a position that moves on
/// the test's manual clock while it plays, by its speed's rate of media seconds per second. As
/// AVPlayer's periodic observer does, it tells its position in whole seconds; a pause answers
/// it exactly.
#[derive(Debug)]
struct FakePlayer {
    clock: ManualClock,
    state: Mutex<FakeState>,
}

#[derive(Debug, Default)]
struct FakeState {
    media: Option<Media>,
    playing: bool,
    /// Where it was when it last started playing, paused, or was moved.
    at: f64,
    /// When that was.
    since: Option<Instant>,
    speed: Speed,
}

impl FakePlayer {
    fn new(clock: &ManualClock) -> Arc<Self> {
        Arc::new(Self {
            clock: clock.clone(),
            state: Mutex::default(),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What it plays.
    fn media(&self) -> Option<Media> {
        self.state().media.clone()
    }

    fn playing(&self) -> bool {
        self.state().playing
    }

    /// The speed it plays at, or would play on at.
    fn speed(&self) -> Speed {
        self.state().speed
    }

    /// Where it is, exactly.
    fn exact(&self) -> f64 {
        let state = self.state();
        match (state.playing, state.since) {
            (true, Some(since)) => {
                state.at + (self.clock.now() - since).as_secs_f64() * f64::from(state.speed.rate())
            }
            _ => state.at,
        }
    }

    /// Moves it to `at` now, playing or not.
    fn set(&self, playing: bool, at: f64) {
        let now = self.clock.now();
        let mut state = self.state();
        state.playing = playing;
        state.at = at;
        state.since = Some(now);
    }
}

impl LocalPlayer for FakePlayer {
    fn load(&self, media: &Media) {
        self.set(true, media.start_at);
        let mut state = self.state();
        state.media = Some(media.clone());
        state.speed = media.speed;
    }

    fn play(&self) {
        self.set(true, self.exact());
    }

    fn pause(&self) -> f64 {
        let at = self.exact();
        self.set(false, at);
        at
    }

    fn seek(&self, position: f64) {
        let playing = self.playing();
        self.set(playing, position);
    }

    fn set_speed(&self, speed: Speed) {
        let playing = self.playing();
        self.set(playing, self.exact());
        self.state().speed = speed;
    }

    fn unload(&self) {
        *self.state() = FakeState::default();
    }

    fn position(&self) -> f64 {
        self.exact().floor()
    }
}

/// An App with Local playback through a fake player: the player, and where its events go.
struct Phone {
    app: App,
    player: Arc<FakePlayer>,
    events: mpsc::UnboundedSender<PlayerEvent>,
}

impl Device {
    /// Launches the App on this device with a [`FakePlayer`] on `clock`, as [`Device::launch`]
    /// does without one.
    async fn launch_playing(&self, clock: &ManualClock) -> Phone {
        dioxus::fullstack::set_server_url("");
        dioxus::fullstack::clear_request_headers();
        let player = FakePlayer::new(clock);
        let (events, received) = mpsc::unbounded_channel();
        let mut app = App::open(Arc::new(self.clone()), Some(self.locale)).with_local_player(
            Arc::clone(&player) as Arc<dyn LocalPlayer>,
            received,
            Arc::new(clock.clone()),
        );
        app.start().await;
        Phone {
            app,
            player,
            events,
        }
    }
}

/// Launches the App with a fake player on `clock`, enters `bridge`'s URL, logs in as `user` on
/// the Library Server at `library_server`, and opens episode `n` of the seeded podcast.
async fn on_episode_with_player(
    device: &Device,
    bridge: &TestBridge,
    library_server: &str,
    user: &AbsUser,
    clock: &ManualClock,
    abs: &Audiobookshelf,
    n: usize,
) -> Phone {
    let mut phone = device.launch_playing(clock).await;
    phone.app.submit_bridge_url(bridge.url()).await;
    phone
        .app
        .log_in(library_server, ApiKey::new(&user.api_key.key))
        .await;
    open_episode(&mut phone.app, abs, n).await;
    phone
}

/// Waits up to ten seconds for `user`'s Progress in `item` to be `expected`.
async fn progress_becomes(
    abs: &Audiobookshelf,
    user: &AbsUser,
    item: &ItemId,
    expected: (f64, bool),
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let progress = abs.item_progress(user, item).await;
        if progress == Some(expected) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Progress {progress:?}, not {expected:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits up to ten seconds for `done`.
async fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// How long a step that sends nothing is given to send something all the same, before a test
/// takes it that nothing was sent.
const QUIET: Duration = Duration::from_millis(300);

/// The Progress writes `log`, a proxy's in front of the Library Server, saw after [`QUIET`].
async fn progress_writes(log: &ProxyLog) -> usize {
    tokio::time::sleep(QUIET).await;
    requests(log, "PATCH /api/me/progress/")
}

/// A Bridge whose Library Server "Home" is the shared Audiobookshelf behind a proxy that logs
/// every request.
fn bridge_behind_logging_proxy() -> (TestBridge, Arc<Audiobookshelf>, String, ProxyLog) {
    let abs = Audiobookshelf::shared();
    let (proxy, log) = proxy(abs.address(), |_, _| false);
    let bridge = TestBridge::start(&named_library_server_toml(&proxy, "Home"));
    (bridge, abs, proxy, log)
}

/// The HTTP status of a `GET` of `url`, a full URL on `bridge`.
async fn status_of(bridge: &TestBridge, url: &str) -> u16 {
    let path = url.strip_prefix(bridge.url()).expect("a URL on the Bridge");
    bridge
        .api()
        .fetch(reqwest::Method::GET, path, None)
        .await
        .status()
        .as_u16()
}

#[test]
fn playing_on_the_phone_starts_at_the_progress_from_the_bridges_stream() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        abs.set_progress(
            &user,
            &episode.library_item,
            episode.episode.as_deref(),
            123.0,
            false,
        )
        .await;
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 1).await;
        assert!(app.can_play_on_phone());
        assert_eq!(app.local_status(), None);

        app.play_on_phone().await;

        assert_eq!(app.screen(), &Screen::NowPlaying { notice: None });
        let media = player.media().expect("the player was loaded");
        // The stream and cover on the App's own Bridge URL, whatever address the Bridge has.
        assert!(
            media.url.starts_with(&format!("{}/stream/", bridge.url())),
            "{}",
            media.url
        );
        assert!(media.url.ends_with("/Episode%202.wav"), "{}", media.url);
        let artwork = media.artwork_url.clone().expect("the podcast's cover");
        assert!(
            artwork.starts_with(&format!("{}/cover/", bridge.url())),
            "{artwork}"
        );
        assert_eq!(
            (
                media.start_at,
                media.title.as_str(),
                media.artist.as_deref(),
                media.duration
            ),
            (123.0, "Episode 2", Some("The Clacks Hour"), Some(900.0))
        );
        // Neither URL shows in the App's debug output.
        let shown = format!("{media:?} {:?}", app.local_status());
        assert!(
            !shown.contains("/stream/") && !shown.contains("/cover/"),
            "{shown}"
        );
        assert!(player.playing());
        assert_eq!(status_of(&bridge, &media.url).await, 200);
        assert_eq!(status_of(&bridge, &artwork).await, 200);
        assert_eq!(
            app.local_status(),
            Some(LocalStatus {
                item: episode.clone(),
                title: "Episode 2".into(),
                artist: Some("The Clacks Hour".into()),
                artwork_url: Some(artwork),
                duration: Some(900.0),
                position: 123.0,
                playing: true,
                speed: Speed::Normal,
                report_failed: None,
            })
        );

        // Leaving Now playing keeps it playing, and it can be opened again.
        app.go_back();
        assert!(
            matches!(app.screen(), Screen::Item { .. }),
            "{:?}",
            app.screen()
        );
        assert!(player.playing());
        app.open_libraries().await;
        app.open_now_playing();
        assert_eq!(app.screen(), &Screen::NowPlaying { notice: None });
        app.go_back();

        // A Finished episode starts from the beginning; the one playing ends first, its
        // position written.
        let finished = abs.seeded().episode(0);
        abs.set_progress(
            &user,
            &finished.library_item,
            finished.episode.as_deref(),
            590.0,
            true,
        )
        .await;
        clock.advance(Duration::from_secs(4));
        open_episode(&mut app, &abs, 0).await;
        app.play_on_phone().await;
        let replaced = media;
        let media = player.media().expect("the player was loaded");
        assert_eq!((media.title.as_str(), media.start_at), ("Episode 1", 0.0));
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((127.0, false))
        );
        assert_eq!(status_of(&bridge, &replaced.url).await, 404);

        // An App without a player of its own offers no Local playback.
        let mut elsewhere = logged_in(&Device::new(), &bridge, &abs, &user).await;
        open_episode(&mut elsewhere, &abs, 1).await;
        assert!(!elsewhere.can_play_on_phone());
        elsewhere.play_on_phone().await;
        assert!(matches!(
            elsewhere.screen(),
            Screen::Item { notice: None, .. }
        ));
    });
}

/// Every 30 seconds of playing (not a second before), and at once on pause, skip and stop,
/// each at the exact position; nothing while paused; the timer starts over after a skip.
#[test]
fn local_playback_reports_every_30_seconds_and_at_once_on_pause_skip_and_stop() {
    let (bridge, abs, proxy, log) = bridge_behind_logging_proxy();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(2);
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, &proxy, &user, &clock, &abs, 2).await;
        app.play_on_phone().await;
        let stream = player.media().unwrap().url;
        let writes = progress_writes(&log).await;

        clock.advance(Duration::from_secs(29));
        assert_eq!(progress_writes(&log).await, writes);
        clock.advance(Duration::from_secs(1));
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;

        // Where the pause stopped it, to the fraction.
        clock.advance(Duration::from_millis(10_500));
        app.toggle_local().await;
        assert!(!player.playing());
        assert!(app.local_status().is_some_and(|status| !status.playing));
        progress_becomes(&abs, &user, &episode, (40.5, false)).await;

        // Paused: no reports, and playing on reports nothing either.
        let writes = progress_writes(&log).await;
        clock.advance(Duration::from_secs(60));
        assert_eq!(progress_writes(&log).await, writes);
        app.toggle_local().await;
        assert!(player.playing());
        assert_eq!(progress_writes(&log).await, writes);

        clock.advance(Duration::from_millis(4_500));
        app.skip_local(LocalSkip::Forward30).await;
        progress_becomes(&abs, &user, &episode, (75.0, false)).await;
        app.skip_local(LocalSkip::Back15).await;
        progress_becomes(&abs, &user, &episode, (60.0, false)).await;

        // The timer starts over from the skip.
        let writes = progress_writes(&log).await;
        clock.advance(Duration::from_secs(29));
        assert_eq!(progress_writes(&log).await, writes);
        clock.advance(Duration::from_secs(1));
        progress_becomes(&abs, &user, &episode, (90.0, false)).await;

        clock.advance(Duration::from_millis(7_250));
        app.stop_local().await;
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((97.25, false))
        );
        assert!(
            matches!(app.screen(), Screen::Item { notice: None, .. }),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.local_status(), None);
        assert_eq!(player.media(), None);
        assert_eq!(status_of(&bridge, &stream).await, 404);
        app.open_now_playing();
        assert!(matches!(app.screen(), Screen::Item { .. }));
    });
}

/// Now playing offers 1.0× to 2.0×, at 1.0× at first. A speed applies at once, playing or
/// paused, without moving, playing on or reporting; Progress stays in seconds into the Item at
/// any speed: on the timer, at a pause, a skip and the stop.
#[test]
fn a_local_speed_applies_at_once_and_progress_stays_in_seconds_into_the_item() {
    let (bridge, abs, proxy, log) = bridge_behind_logging_proxy();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(2);
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, &proxy, &user, &clock, &abs, 2).await;
        app.play_on_phone().await;
        assert_eq!(app.local_status().map(|s| s.speed), Some(Speed::Normal));
        assert_eq!(
            Speed::ALL.map(|speed| i18n::speed(Language::English, speed)),
            ["1.0×", "1.25×", "1.5×", "1.75×", "2.0×"]
        );
        assert_eq!(
            Speed::ALL.map(|speed| i18n::speed(Language::German, speed)),
            ["1,0×", "1,25×", "1,5×", "1,75×", "2,0×"]
        );

        clock.advance(Duration::from_secs(4));
        let writes = progress_writes(&log).await;
        app.set_local_speed(Speed::X2).await;
        assert_eq!((player.speed(), player.exact()), (Speed::X2, 4.0));
        assert!(player.playing());
        assert_eq!(app.local_status().map(|s| s.speed), Some(Speed::X2));
        assert_eq!(progress_writes(&log).await, writes);
        // The timer still reports every 30 s on the clock, each in seconds into the episode.
        clock.advance(Duration::from_secs(26));
        progress_becomes(&abs, &user, &episode, (56.0, false)).await;

        clock.advance(Duration::from_millis(10_250));
        app.toggle_local().await;
        progress_becomes(&abs, &user, &episode, (76.5, false)).await;

        // Paused, a speed neither plays on nor moves; it plays at it once played on.
        let writes = progress_writes(&log).await;
        app.set_local_speed(Speed::X1_5).await;
        assert!(!player.playing());
        assert_eq!((player.speed(), player.exact()), (Speed::X1_5, 76.5));
        assert_eq!(app.local_status().map(|s| s.speed), Some(Speed::X1_5));
        assert_eq!(progress_writes(&log).await, writes);
        app.toggle_local().await;
        clock.advance(Duration::from_secs(3));
        app.skip_local(LocalSkip::Forward30).await;
        progress_becomes(&abs, &user, &episode, (111.0, false)).await;
        app.skip_local(LocalSkip::Back15).await;
        progress_becomes(&abs, &user, &episode, (96.0, false)).await;

        clock.advance(Duration::from_secs(1));
        app.stop_local().await;
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((97.5, false))
        );
    });
}

/// Plays `item` on the phone from its Item screen, and answers the speed it plays at.
async fn plays_at(app: &mut App, item: &ItemId) -> Speed {
    app.open_item(item.clone()).await;
    app.play_on_phone().await;
    assert_eq!(app.screen(), &Screen::NowPlaying { notice: None });
    app.local_status().expect("playing on the phone").speed
}

/// An audiobook's [`ItemId`].
fn book(library_item: &str) -> ItemId {
    ItemId {
        library_item: library_item.to_owned(),
        episode: None,
    }
}

/// Episodes of one podcast share a speed, and books of one audiobook Library do, kept on the
/// device across launches; another podcast or audiobook Library keeps its own. Another Library
/// Server never takes them up, though its ids are the same; a file from before speeds reads
/// as 1.0× everywhere.
#[test]
fn a_local_speed_is_kept_per_podcast_and_audiobook_library_on_its_library_server() {
    let (bridge, abs, second) = bridge_with_two_library_servers();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let seeded = abs.seeded();
        let twins = abs.twin_books().await;
        let crowded = abs.crowded_podcast().await;
        let user = abs
            .new_user_seeing(&[
                &seeded.audiobook_library,
                &seeded.podcast_library,
                &twins.library,
                &crowded.library,
            ])
            .await;
        let other_podcast = ItemId {
            library_item: crowded.podcast.clone(),
            episode: Some(crowded.episodes[0].clone()),
        };
        let mut phone = device.launch_playing(&clock).await;
        phone.app.submit_bridge_url(bridge.url()).await;
        phone
            .app
            .log_in(abs.base_url(), ApiKey::new(&user.api_key.key))
            .await;
        assert_eq!(
            plays_at(&mut phone.app, &seeded.episode(0)).await,
            Speed::Normal
        );
        phone.app.set_local_speed(Speed::X1_5).await;
        assert_eq!(
            plays_at(&mut phone.app, &book(&twins.books[0])).await,
            Speed::Normal
        );
        phone.app.set_local_speed(Speed::X2).await;
        assert_eq!(phone.player.speed(), Speed::X2);
        drop(phone);

        let Phone {
            mut app, player, ..
        } = device.launch_playing(&clock).await;
        assert_on_home(&app);
        assert_eq!(plays_at(&mut app, &seeded.episode(2)).await, Speed::X1_5);
        assert_eq!(player.speed(), Speed::X1_5);
        assert_eq!(plays_at(&mut app, &other_podcast).await, Speed::Normal);
        assert_eq!(plays_at(&mut app, &book(&twins.books[1])).await, Speed::X2);
        assert_eq!(
            plays_at(&mut app, &book(&seeded.silence)).await,
            Speed::Normal
        );

        // Second is the same Audiobookshelf behind another URL: the same ids, its own speeds.
        log_in_elsewhere(&mut app, &second, &user).await;
        assert_on_home(&app);
        assert_eq!(plays_at(&mut app, &seeded.episode(1)).await, Speed::Normal);
        assert_eq!(
            plays_at(&mut app, &book(&twins.books[0])).await,
            Speed::Normal
        );
        app.set_local_speed(Speed::X1_25).await;
        app.switch_to(abs.base_url()).await;
        assert_eq!(plays_at(&mut app, &book(&twins.books[1])).await, Speed::X2);
        assert_eq!(plays_at(&mut app, &seeded.episode(1)).await, Speed::X1_5);
        app.switch_to(&second).await;
        assert_eq!(
            plays_at(&mut app, &book(&twins.books[1])).await,
            Speed::X1_25
        );
        app.stop_local().await;

        // Back to 1.0× for the podcast, kept across a launch; its audiobook Library keeps 2.0×.
        app.switch_to(abs.base_url()).await;
        assert_eq!(plays_at(&mut app, &seeded.episode(0)).await, Speed::X1_5);
        app.set_local_speed(Speed::Normal).await;
        app.stop_local().await;
        drop((app, player));
        let Phone {
            mut app, player, ..
        } = device.launch_playing(&clock).await;
        assert_on_home(&app);
        assert_eq!(plays_at(&mut app, &seeded.episode(2)).await, Speed::Normal);
        assert_eq!(player.speed(), Speed::Normal);
        assert_eq!(plays_at(&mut app, &book(&twins.books[0])).await, Speed::X2);
        app.stop_local().await;
        drop((app, player));

        // As an App from before speeds left the file.
        device.edit(|json| {
            json.as_object_mut().unwrap().remove("speeds");
        });
        let Phone { mut app, .. } = device.launch_playing(&clock).await;
        assert_on_home(&app);
        assert_eq!(
            plays_at(&mut app, &book(&twins.books[0])).await,
            Speed::Normal
        );
        app.stop_local().await;
    });
}

/// A speed that couldn't be saved still plays, says so on Now playing and is gone at a launch
/// from what the device then held; the next speed that saves clears that notice and is kept.
#[test]
fn a_local_speed_that_could_not_be_saved_says_so_until_one_is() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let seeded = abs.seeded();
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 0).await;
        app.play_on_phone().await;

        device.fail_saves.store(true, Ordering::SeqCst);
        app.set_local_speed(Speed::X1_5).await;
        assert_eq!(player.speed(), Speed::X1_5);
        assert_eq!(app.now_playing_notice(), Some(Notice::StorageSave));
        // What a relaunch now would find, launched once this App is done: Apps in one process
        // share the Bridge URL and headers.
        let before = Device::new();
        std::fs::copy(device.path(), before.path()).unwrap();
        device.fail_saves.store(false, Ordering::SeqCst);

        app.set_local_speed(Speed::X2).await;
        assert_eq!(player.speed(), Speed::X2);
        assert_eq!(app.now_playing_notice(), None);
        app.stop_local().await;
        drop((app, player));

        let Phone { mut app, .. } = before.launch_playing(&clock).await;
        assert_eq!(plays_at(&mut app, &seeded.episode(2)).await, Speed::Normal);
        app.stop_local().await;
        drop(app);
        let Phone { mut app, .. } = device.launch_playing(&clock).await;
        assert_eq!(plays_at(&mut app, &seeded.episode(2)).await, Speed::X2);
        app.stop_local().await;
    });
}

/// A proxy in front of `abs` that holds every Progress write while the flag it returns is set,
/// and its log.
fn progress_stalling_proxy(abs: &Audiobookshelf) -> (String, ProxyLog, Arc<AtomicBool>) {
    let stall = Arc::new(AtomicBool::new(false));
    let stalled = Arc::clone(&stall);
    let (proxy, log) = proxy_answering(abs.address(), move |_, request| {
        if request.starts_with(b"PATCH /api/me/progress/") {
            while stalled.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        None
    });
    (proxy, log, stall)
}

/// Lets what `stall` holds go after [`QUIET`], while the step it holds back waits.
async fn release_after_quiet(stall: &AtomicBool) {
    tokio::time::sleep(QUIET).await;
    stall.store(false, Ordering::SeqCst);
}

/// Holds the next Progress write behind `stall`, and has the timer report: once it reached the
/// Library Server, it's in flight.
async fn report_held(stall: &AtomicBool, log: &ProxyLog, clock: &ManualClock) {
    let before = requests(log, "PATCH /api/me/progress/");
    stall.store(true, Ordering::SeqCst);
    clock.advance(REPORT_EVERY);
    eventually("the report reached the Library Server", || {
        requests(log, "PATCH /api/me/progress/") == before + 1
    })
    .await;
}

/// While the Bridge takes its time over a report (its Library Server hangs), the player still
/// does at once what the lock screen and the buttons ask.
#[test]
fn a_slow_report_holds_back_no_player_action() {
    let abs = Audiobookshelf::shared();
    let (proxy, log, stall) = progress_stalling_proxy(&abs);
    let bridge = TestBridge::start(&named_library_server_toml(&proxy, "Home"));
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app,
            player,
            events,
        } = on_episode_with_player(&device, &bridge, &proxy, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        report_held(&stall, &log, &clock).await;

        let asked = std::time::Instant::now();
        events.send(PlayerEvent::Pause).unwrap();
        eventually("paused", || !player.playing()).await;
        within(Duration::from_secs(1), app.toggle_local()).await;
        assert!(player.playing());
        within(Duration::from_secs(1), app.skip_local(LocalSkip::Forward30)).await;
        assert!(
            asked.elapsed() < Duration::from_secs(3),
            "{:?}",
            asked.elapsed()
        );

        // Once the Library Server answers again, the newest position lands; the pause's, given
        // way to the skip's, is never sent.
        stall.store(false, Ordering::SeqCst);
        progress_becomes(&abs, &user, &episode, (60.0, false)).await;
        assert_eq!(progress_writes(&log).await, 2);
    });
}

/// Stop while a report is on its way: the end goes after it, so the Stop's position is what
/// stays.
#[test]
fn a_stop_behind_a_slow_report_writes_where_it_stopped_last() {
    let abs = Audiobookshelf::shared();
    let (proxy, log, stall) = progress_stalling_proxy(&abs);
    let bridge = TestBridge::start(&named_library_server_toml(&proxy, "Home"));
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone { mut app, .. } =
            on_episode_with_player(&device, &bridge, &proxy, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        report_held(&stall, &log, &clock).await;

        clock.advance(Duration::from_secs(5));
        tokio::join!(app.stop_local(), release_after_quiet(&stall));

        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((35.0, false))
        );
        assert_eq!(progress_writes(&log).await, 2);
        assert!(
            matches!(app.screen(), Screen::Item { notice: None, .. }),
            "{:?}",
            app.screen()
        );
    });
}

/// The Item ends while a report is on its way, and the person plays another at once: the end
/// reaches the Bridge first, writing the end, and the new Item plays without a word about it.
#[test]
fn an_end_on_its_way_lands_before_the_next_item_starts() {
    let abs = Audiobookshelf::shared();
    let (proxy, log, stall) = progress_stalling_proxy(&abs);
    let bridge = TestBridge::start(&named_library_server_toml(&proxy, "Home"));
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app,
            player,
            events,
        } = on_episode_with_player(&device, &bridge, &proxy, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        report_held(&stall, &log, &clock).await;
        events.send(PlayerEvent::Ended).unwrap();
        eventually("Local playback ended", || app.local_status().is_none()).await;

        app.go_back();
        open_episode(&mut app, &abs, 0).await;
        tokio::join!(app.play_on_phone(), release_after_quiet(&stall));

        progress_becomes(&abs, &user, &episode, (900.0, true)).await;
        assert_eq!(app.screen(), &Screen::NowPlaying { notice: None });
        assert_eq!(
            player.media().map(|media| media.title),
            Some("Episode 1".into())
        );
        tokio::time::sleep(QUIET).await;
        assert!(!app.local_halted());
        assert!(player.playing());
    });
}

/// The last write of the Item playing fails as the next one starts: the new Now playing says
/// so, as being about the Item before, until a report of the new one fails, which says why
/// instead. Should the start fail too, why nothing plays is what the Item screen says.
#[test]
fn a_failed_stop_of_the_item_before_shows_on_the_next_now_playing() {
    let abs = Audiobookshelf::shared();
    let (fail_writes, fail_items) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (proxy, _) = proxy(abs.address(), {
        let (fail_writes, fail_items) = (Arc::clone(&fail_writes), Arc::clone(&fail_items));
        move |_, request| {
            (fail_writes.load(Ordering::SeqCst) && request.starts_with(b"PATCH /api/me/progress/"))
                || (fail_items.load(Ordering::SeqCst) && request.starts_with(b"GET /api/items/"))
        }
    });
    let bridge = TestBridge::start(&named_library_server_toml(&proxy, "Home"));
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, &proxy, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        clock.advance(Duration::from_secs(8));

        fail_writes.store(true, Ordering::SeqCst);
        app.go_back();
        open_episode(&mut app, &abs, 0).await;
        app.play_on_phone().await;

        assert_eq!(
            app.screen(),
            &Screen::NowPlaying {
                notice: Some(Notice::LocalEndNotSaved(ApiError::LibraryServerUnreachable))
            }
        );
        assert_eq!(
            notice_texts(&mut app).await,
            (
                "Ook couldn't save where the episode or audiobook before this one stopped. \
                 Clacks can't reach this Library Server right now. Please try again later."
                    .to_owned(),
                "Ook konnte nicht speichern, wo die Folge oder das Hörbuch davor aufgehört hat. \
                 Clacks erreicht diesen Library Server gerade nicht. Bitte versuche es später \
                 noch einmal."
                    .to_owned(),
            )
        );
        assert_eq!(
            player.media().map(|media| media.title),
            Some("Episode 1".into())
        );
        assert!(player.playing());
        assert_eq!(
            abs.item_progress(&user, &abs.seeded().episode(1)).await,
            None
        );

        // A report of the Item playing that fails says why over the Item before's.
        assert_eq!(
            app.now_playing_notice(),
            Some(Notice::LocalEndNotSaved(ApiError::LibraryServerUnreachable))
        );
        clock.advance(Duration::from_secs(30));
        eventually("the failed report shows over the Item before's", || {
            app.now_playing_notice() == Some(Notice::Api(ApiError::LibraryServerUnreachable))
        })
        .await;

        // The stop fails, and so does the next start.
        app.go_back();
        open_episode(&mut app, &abs, 1).await;
        fail_items.store(true, Ordering::SeqCst);
        app.play_on_phone().await;

        assert!(
            matches!(
                app.screen(),
                Screen::Item {
                    notice: Some(Notice::Api(ApiError::LibraryServerUnreachable)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(player.media(), None);
        assert_eq!(app.local_status(), None);
    });
}

/// The Item plays to its end, but its last write fails: the App says so, on the screen shown
/// (Now playing) when the UI asks; or, when another Item is played before it asked, on that
/// one's Now playing, as being about the Item before.
#[test]
fn a_failed_write_at_the_end_of_the_item_is_said() {
    let (bridge, abs, proxy, failing) = bridge_behind_proxy();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let Phone {
            mut app,
            player,
            events,
        } = on_episode_with_player(&device, &bridge, &proxy, &user, &clock, &abs, 1).await;
        *failing.lock().unwrap() = Some("PATCH /api/me/progress/");

        app.play_on_phone().await;
        events.send(PlayerEvent::Ended).unwrap();
        eventually("the end failed", || app.local_halted()).await;
        app.show_local_halted().await;
        assert_eq!(
            app.screen(),
            &Screen::NowPlaying {
                notice: Some(Notice::Api(ApiError::LibraryServerUnreachable))
            }
        );

        // Played again to its end; the next Item plays before the UI asks.
        app.go_back();
        app.play_on_phone().await;
        events.send(PlayerEvent::Ended).unwrap();
        eventually("Local playback ended", || app.local_status().is_none()).await;
        app.go_back();
        open_episode(&mut app, &abs, 0).await;
        app.play_on_phone().await;

        assert_eq!(
            app.screen(),
            &Screen::NowPlaying {
                notice: Some(Notice::LocalEndNotSaved(ApiError::LibraryServerUnreachable))
            }
        );
        assert_eq!(
            player.media().map(|media| media.title),
            Some("Episode 1".into())
        );
        assert!(!app.local_halted());
        assert_eq!(
            abs.item_progress(&user, &abs.seeded().episode(1)).await,
            None
        );
    });
}

/// The Item's end, or the player failing, finds the key rejected: that ends the session
/// (Login), more than anything else does; playing another Item first starts nothing.
#[test]
fn a_rejected_key_at_an_end_nobody_waits_for_leads_to_login() {
    let (bridge, abs, _) = bridge_with_abs();
    // Between the App and the Bridge, to see what the App asks.
    let bridge_address = bridge.url().strip_prefix("http://").unwrap();
    let (front, log) = proxy(bridge_address, |_, _| false);
    let clock = ManualClock::new();
    run(async || {
        for event in [PlayerEvent::Ended, PlayerEvent::Failed] {
            let user = abs.new_user().await;
            let Phone {
                mut app,
                player,
                events,
            } = Device::new().launch_playing(&clock).await;
            app.submit_bridge_url(&front).await;
            app.log_in(abs.base_url(), ApiKey::new(&user.api_key.key))
                .await;
            open_episode(&mut app, &abs, 1).await;
            app.play_on_phone().await;
            // The stream and cover on the App's own Bridge URL, the front's, not the Bridge's.
            let media = player.media().expect("the player was loaded");
            assert!(
                media.url.starts_with(&format!("{front}/stream/")),
                "{}",
                media.url
            );
            let artwork = media.artwork_url.expect("the podcast's cover");
            assert!(artwork.starts_with(&format!("{front}/cover/")), "{artwork}");
            let starts = requests(&log, "POST /api/local/start ");
            abs.delete_api_key(&user.api_key).await;
            match event {
                // On the Item screen, playing it again right after the end.
                PlayerEvent::Ended => {
                    app.go_back();
                    events.send(event).unwrap();
                    eventually("Local playback ended", || app.local_status().is_none()).await;
                    app.play_on_phone().await;
                }
                // On Now playing, the UI asking once the end's answer came back.
                _ => {
                    events.send(event).unwrap();
                    eventually("the end's answer ended the session", || {
                        app.local_halt_ends_session()
                    })
                    .await;
                    app.show_local_halted().await;
                }
            }

            assert!(
                matches!(
                    app.screen(),
                    Screen::Login {
                        notice: Some(Notice::Api(ApiError::ApiKeyRejected)),
                        ..
                    }
                ),
                "{event:?}: {:?}",
                app.screen()
            );
            assert!(app.session().is_none(), "{event:?}");
            assert_eq!(
                requests(&log, "POST /api/local/start "),
                starts,
                "{event:?}"
            );
            assert_eq!(player.media(), None, "{event:?}");
        }
    });
}

/// A report the Bridge answers only after Stop, finding the Local session gone (another start
/// in the same session replaced it meanwhile), adds nothing to what the Stop's own answer said.
#[test]
fn a_report_answered_after_stop_changes_nothing() {
    let (bridge, abs, _) = bridge_with_abs();
    let stall = Arc::new(AtomicBool::new(false));
    let stalled = Arc::clone(&stall);
    // Between the App and the Bridge: holds the App's reports.
    let bridge_address = bridge.url().strip_prefix("http://").unwrap();
    let (front, log) = proxy_answering(bridge_address, move |_, request| {
        if request.starts_with(b"POST /api/local/report ") {
            while stalled.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        None
    });
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let Phone {
            mut app, player, ..
        } = device.launch_playing(&clock).await;
        app.submit_bridge_url(&front).await;
        app.log_in(abs.base_url(), ApiKey::new(&user.api_key.key))
            .await;
        open_episode(&mut app, &abs, 1).await;
        app.play_on_phone().await;
        stall.store(true, Ordering::SeqCst);
        clock.advance(REPORT_EVERY);
        eventually("the report is on its way", || {
            requests(&log, "POST /api/local/report ") == 1
        })
        .await;
        bridge
            .api()
            .start_local(&session(&app), &abs.seeded().episode(0))
            .await;

        clock.advance(Duration::from_secs(5));
        tokio::join!(app.stop_local(), release_after_quiet(&stall));

        assert!(
            matches!(
                app.screen(),
                Screen::Item {
                    notice: Some(Notice::Api(ApiError::NoLocalSession)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(player.media(), None);
        tokio::time::sleep(QUIET).await;
        assert!(!app.local_halted());
    });
}

#[test]
fn remote_commands_interruptions_and_the_end_act_like_the_buttons() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(0);
        let Phone {
            mut app,
            player,
            events,
        } = on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 0).await;
        app.play_on_phone().await;
        let stream = player.media().unwrap().url;
        let playing = || player.playing();

        clock.advance(Duration::from_secs(12));
        events.send(PlayerEvent::Pause).unwrap();
        progress_becomes(&abs, &user, &episode, (12.0, false)).await;
        assert!(!playing());
        events.send(PlayerEvent::Play).unwrap();
        eventually("playing again", playing).await;

        clock.advance(Duration::from_secs(20));
        events.send(PlayerEvent::Skip(LocalSkip::Back15)).unwrap();
        progress_becomes(&abs, &user, &episode, (17.0, false)).await;
        events
            .send(PlayerEvent::Skip(LocalSkip::Forward30))
            .unwrap();
        progress_becomes(&abs, &user, &episode, (47.0, false)).await;

        // A call pauses, writing where; its end resumes when iOS says so, and only then.
        clock.advance(Duration::from_secs(3));
        events.send(PlayerEvent::InterruptionBegan).unwrap();
        progress_becomes(&abs, &user, &episode, (50.0, false)).await;
        assert!(!playing());
        events
            .send(PlayerEvent::InterruptionEnded { resume: false })
            .unwrap();
        tokio::time::sleep(QUIET).await;
        assert!(!playing());
        events.send(PlayerEvent::Play).unwrap();
        eventually("playing by hand", playing).await;
        events.send(PlayerEvent::InterruptionBegan).unwrap();
        eventually("paused by the call", || !playing()).await;
        events
            .send(PlayerEvent::InterruptionEnded { resume: true })
            .unwrap();
        eventually("resumed after the call", playing).await;

        events.send(PlayerEvent::Toggle).unwrap();
        eventually("paused by the toggle", || !playing()).await;
        events.send(PlayerEvent::Toggle).unwrap();
        eventually("playing by the toggle", playing).await;
        // Paused by hand, an interruption's end doesn't resume.
        events.send(PlayerEvent::Pause).unwrap();
        events.send(PlayerEvent::InterruptionBegan).unwrap();
        events
            .send(PlayerEvent::InterruptionEnded { resume: true })
            .unwrap();
        events.send(PlayerEvent::Skip(LocalSkip::Back15)).unwrap();
        progress_becomes(&abs, &user, &episode, (35.0, false)).await;
        assert!(!playing());
        // Nor after the person played and paused during the interruption.
        events.send(PlayerEvent::Play).unwrap();
        events.send(PlayerEvent::InterruptionBegan).unwrap();
        events.send(PlayerEvent::Play).unwrap();
        events.send(PlayerEvent::Pause).unwrap();
        events
            .send(PlayerEvent::InterruptionEnded { resume: true })
            .unwrap();
        events.send(PlayerEvent::Skip(LocalSkip::Back15)).unwrap();
        progress_becomes(&abs, &user, &episode, (20.0, false)).await;
        assert!(!playing());

        // The end writes the end, which the Library Server takes as Finished, and the Local
        // session ends, with nothing to tell.
        events.send(PlayerEvent::Ended).unwrap();
        progress_becomes(&abs, &user, &episode, (600.0, true)).await;
        eventually("Local playback ended", || app.local_status().is_none()).await;
        assert_eq!(player.media(), None);
        assert_eq!(status_of(&bridge, &stream).await, 404);
        assert!(!app.local_halted());
        app.toggle_local().await;
        assert_eq!(app.screen(), &Screen::NowPlaying { notice: None });
    });
}

#[test]
fn a_failed_report_keeps_playing_and_says_why() {
    let (bridge, abs, proxy, failing) = bridge_behind_proxy();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, &proxy, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;

        *failing.lock().unwrap() = Some("PATCH /api/me/progress/");
        clock.advance(Duration::from_secs(30));
        let failed = || {
            app.local_status().is_some_and(|status| {
                status.report_failed == Some(ApiError::LibraryServerUnreachable)
            })
        };
        eventually("the failed report is shown", failed).await;
        assert!(player.playing());
        assert_eq!(abs.item_progress(&user, &episode).await, None);

        *failing.lock().unwrap() = None;
        clock.advance(Duration::from_secs(5));
        app.toggle_local().await;
        progress_becomes(&abs, &user, &episode, (35.0, false)).await;
        eventually("the failure is gone once a report lands", || {
            app.local_status()
                .is_some_and(|status| status.report_failed.is_none())
        })
        .await;
        assert!(!app.local_halted());
    });
}

/// A pause's report the Library Server fails is said, and not tried again: only a lost Bridge
/// is. Once the Library Server is back, nothing is written until the person acts.
#[test]
fn a_paused_report_the_library_server_fails_is_not_sent_again() {
    let (bridge, abs, proxy, failing) = bridge_behind_proxy();
    let (front, log, _) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, player, ..
        } = Device::new().launch_playing(&clock).await;
        app.submit_bridge_url(&front).await;
        app.log_in(&proxy, ApiKey::new(&user.api_key.key)).await;
        open_episode(&mut app, &abs, 1).await;
        app.play_on_phone().await;
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;
        assert!(
            app.local_status()
                .is_some_and(|status| status.report_failed.is_none())
        );

        *failing.lock().unwrap() = Some("PATCH /api/me/progress/");
        clock.advance(Duration::from_secs(10));
        app.toggle_local().await;
        eventually("the pause's failed report is shown", || {
            app.local_status().is_some_and(|status| {
                status.report_failed == Some(ApiError::LibraryServerUnreachable)
            })
        })
        .await;
        let tried = reports_sent(&log).await;
        clock.advance(REPORT_EVERY * 2);
        assert_eq!(reports_sent(&log).await, tried);

        *failing.lock().unwrap() = None;
        clock.advance(REPORT_EVERY * 2);
        assert_eq!(reports_sent(&log).await, tried);
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((30.0, false))
        );
        assert!(!player.playing());
        assert!(!app.local_halted());
    });
}

/// A proxy in front of `bridge`, standing for the network between the App and it: while the
/// flag it returns is set, every connection drops without an answer. Its log has each request.
fn bridge_behind_outage(bridge: &TestBridge) -> (String, ProxyLog, Arc<AtomicBool>) {
    let down = Arc::new(AtomicBool::new(false));
    let dropped = Arc::clone(&down);
    let bridge_address = bridge.url().strip_prefix("http://").unwrap();
    let (front, log) = proxy_answering(bridge_address, move |_, _| {
        dropped.load(Ordering::SeqCst).then_some(b"".as_slice())
    });
    (front, log, down)
}

/// Launches the App with a fake player on `clock`, enters `front` as the Bridge's URL, logs in
/// as `user` on the shared Audiobookshelf and opens episode `n` of the seeded podcast.
async fn on_episode_through(
    front: &str,
    user: &AbsUser,
    clock: &ManualClock,
    abs: &Audiobookshelf,
    n: usize,
) -> Phone {
    on_episode_of(front, abs.base_url(), user, clock, abs, n).await
}

/// As [`on_episode_through`], logging in on the Library Server at `library_server`.
async fn on_episode_of(
    front: &str,
    library_server: &str,
    user: &AbsUser,
    clock: &ManualClock,
    abs: &Audiobookshelf,
    n: usize,
) -> Phone {
    let mut phone = Device::new().launch_playing(clock).await;
    phone.app.submit_bridge_url(front).await;
    phone
        .app
        .log_in(library_server, ApiKey::new(&user.api_key.key))
        .await;
    open_episode(&mut phone.app, abs, n).await;
    phone
}

/// The reports that reached the network after [`QUIET`].
async fn reports_sent(log: &ProxyLog) -> usize {
    tokio::time::sleep(QUIET).await;
    requests(log, "POST /api/local/report ")
}

/// The App loses the Bridge while playing on the phone: it plays on, takes every pause and
/// skip as before, and tries the newest position again every 30 seconds; once the Bridge is
/// back, that position lands on its own, paused and untouched, once, and the notice goes.
#[test]
fn the_newest_position_lands_once_the_bridge_is_back() {
    let (bridge, abs, _) = bridge_with_abs();
    let (front, log, down) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, player, ..
        } = on_episode_through(&front, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;

        down.store(true, Ordering::SeqCst);
        clock.advance(REPORT_EVERY);
        eventually("the report couldn't reach the Bridge", || {
            app.local_status()
                .is_some_and(|status| status.report_failed == Some(ApiError::BridgeUnreachable))
        })
        .await;
        assert!(player.playing());
        app.skip_local(LocalSkip::Forward30).await;
        clock.advance(Duration::from_secs(10));
        app.toggle_local().await;
        assert!(!player.playing());
        // Back below the positions before it: the newest, not the furthest, is kept.
        app.skip_local(LocalSkip::Back15).await;
        assert_eq!(app.local_status().map(|status| status.position), Some(85.0));
        assert_eq!(
            app.now_playing_notice(),
            Some(Notice::Api(ApiError::BridgeUnreachable))
        );

        // Still gone: tried again on the timer, not before.
        let tried = reports_sent(&log).await;
        clock.advance(REPORT_EVERY - Duration::from_secs(1));
        assert_eq!(reports_sent(&log).await, tried);
        clock.advance(Duration::from_secs(1));
        assert_eq!(reports_sent(&log).await, tried + 1);
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((30.0, false))
        );

        down.store(false, Ordering::SeqCst);
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &episode, (85.0, false)).await;
        eventually("the notice goes once the report lands", || {
            app.now_playing_notice().is_none()
        })
        .await;
        assert_eq!(reports_sent(&log).await, tried + 2);

        // Nothing left to send.
        clock.advance(REPORT_EVERY * 3);
        assert_eq!(reports_sent(&log).await, tried + 2);
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((85.0, false))
        );
        assert!(!player.playing());
    });
}

/// The ends that reached the network after [`QUIET`].
async fn ends_sent(log: &ProxyLog) -> usize {
    tokio::time::sleep(QUIET).await;
    requests(log, "POST /api/local/end ")
}

/// On Now playing, with Progress written at 60 seconds, the Bridge goes (`down`), and the
/// person pauses, skips back to 30 and stops: the player stops at once, the end can't reach
/// the Bridge, and Progress stays at 60. Starts on the Item screen.
async fn stopped_back_at_30_while_down(
    app: &mut App,
    player: &FakePlayer,
    clock: &ManualClock,
    abs: &Audiobookshelf,
    user: &AbsUser,
    down: &AtomicBool,
) {
    let episode = abs.seeded().episode(1);
    app.play_on_phone().await;
    clock.advance(REPORT_EVERY);
    progress_becomes(abs, user, &episode, (30.0, false)).await;
    clock.advance(REPORT_EVERY);
    progress_becomes(abs, user, &episode, (60.0, false)).await;
    down.store(true, Ordering::SeqCst);
    app.toggle_local().await;
    app.skip_local(LocalSkip::Back15).await;
    app.skip_local(LocalSkip::Back15).await;
    app.stop_local().await;
    assert_eq!(player.media(), None);
    assert!(
        matches!(
            app.screen(),
            Screen::Item {
                notice: Some(Notice::Api(ApiError::BridgeUnreachable)),
                ..
            }
        ),
        "{:?}",
        app.screen()
    );
    assert_eq!(abs.item_progress(user, &episode).await, Some((60.0, false)));
}

/// Stopped after skipping back while the Bridge is gone: once it is back, the end lands on its
/// own on the timer, once, over the further position written before; the next play on this
/// phone goes on from where it stopped.
#[test]
fn an_end_that_couldnt_reach_the_bridge_lands_once_it_is_back() {
    let (bridge, abs, _) = bridge_with_abs();
    let (front, log, down) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, player, ..
        } = on_episode_through(&front, &user, &clock, &abs, 1).await;
        stopped_back_at_30_while_down(&mut app, &player, &clock, &abs, &user, &down).await;
        assert_eq!(ends_sent(&log).await, 1);

        // Still gone: tried again on the timer, not before.
        clock.advance(REPORT_EVERY - Duration::from_secs(1));
        assert_eq!(ends_sent(&log).await, 1);
        clock.advance(Duration::from_secs(1));
        assert_eq!(ends_sent(&log).await, 2);
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((60.0, false))
        );

        down.store(false, Ordering::SeqCst);
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;
        assert_eq!(ends_sent(&log).await, 3);
        clock.advance(REPORT_EVERY * 3);
        assert_eq!(ends_sent(&log).await, 3);
        assert!(!app.local_halted());

        app.play_on_phone().await;
        assert_eq!(app.screen(), &Screen::NowPlaying { notice: None });
        assert_eq!(player.media().map(|media| media.start_at), Some(30.0));
    });
}

/// The Item ends, or the player fails, while the Bridge is gone: once it is back, the same
/// Progress and Finished land as had the Bridge been there all along, and the App says the
/// same.
#[test]
fn an_end_or_player_failure_while_the_bridge_is_gone_lands_as_it_would_have() {
    let (bridge, abs, _) = bridge_with_abs();
    let (front, log, down) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let episode = abs.seeded().episode(1);
        for (event, expected) in [
            (PlayerEvent::Ended, (900.0, true)),
            (PlayerEvent::Failed, (40.0, false)),
        ] {
            let mut said = Vec::new();
            for offline in [false, true] {
                let user = abs.new_user().await;
                let Phone {
                    mut app,
                    player,
                    events,
                } = on_episode_through(&front, &user, &clock, &abs, 1).await;
                app.play_on_phone().await;
                clock.advance(REPORT_EVERY);
                progress_becomes(&abs, &user, &episode, (30.0, false)).await;
                clock.advance(Duration::from_secs(10));
                let ends = ends_sent(&log).await;

                down.store(offline, Ordering::SeqCst);
                events.send(event).unwrap();
                eventually("Local playback ended", || app.local_status().is_none()).await;
                assert_eq!(player.media(), None, "{event:?}");
                if offline {
                    assert_eq!(ends_sent(&log).await, ends + 1, "{event:?}");
                    down.store(false, Ordering::SeqCst);
                    clock.advance(REPORT_EVERY);
                }
                progress_becomes(&abs, &user, &episode, expected).await;
                assert_eq!(
                    ends_sent(&log).await,
                    ends + if offline { 2 } else { 1 },
                    "{event:?}"
                );
                app.show_local_halted().await;
                said.push(app.screen().clone());
            }
            assert_eq!(said[0], said[1], "{event:?}");
        }
    });
}

/// Back from where the Bridge was gone, the person plays the Item again before the end was
/// tried again, or just as the timer tries it: it goes out first, once, so the start reads the
/// position it stopped at.
#[test]
fn an_end_waiting_for_the_bridge_lands_before_the_next_start_reads_progress() {
    let (bridge, abs, _) = bridge_with_abs();
    let (front, log, down) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let episode = abs.seeded().episode(1);
        for due in [false, true] {
            let user = abs.new_user().await;
            let Phone {
                mut app, player, ..
            } = on_episode_through(&front, &user, &clock, &abs, 1).await;
            stopped_back_at_30_while_down(&mut app, &player, &clock, &abs, &user, &down).await;
            let ends = ends_sent(&log).await;

            down.store(false, Ordering::SeqCst);
            if due {
                clock.advance(REPORT_EVERY);
            }
            app.play_on_phone().await;

            assert_eq!(app.screen(), &Screen::NowPlaying { notice: None }, "{due}");
            assert_eq!(
                player.media().map(|media| media.start_at),
                Some(30.0),
                "{due}"
            );
            assert_eq!(
                abs.item_progress(&user, &episode).await,
                Some((30.0, false)),
                "{due}"
            );
            assert_eq!(ends_sent(&log).await, ends + 1, "{due}");
            // Nothing left of it: the new Local playback reports on.
            clock.advance(REPORT_EVERY);
            progress_becomes(&abs, &user, &episode, (60.0, false)).await;
            assert_eq!(ends_sent(&log).await, ends + 1, "{due}");
        }
    });
}

/// Back from where the Bridge was gone, the person marks the Item Finished before the end was
/// tried again, or just as the timer tries it: the end goes out first, once, and never again
/// over the mark.
#[test]
fn an_end_waiting_for_the_bridge_lands_before_a_mark() {
    let (bridge, abs, _) = bridge_with_abs();
    let (front, log, down) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let episode = abs.seeded().episode(1);
        for due in [false, true] {
            let user = abs.new_user().await;
            let Phone {
                mut app, player, ..
            } = on_episode_through(&front, &user, &clock, &abs, 1).await;
            stopped_back_at_30_while_down(&mut app, &player, &clock, &abs, &user, &down).await;
            let ends = ends_sent(&log).await;

            down.store(false, Ordering::SeqCst);
            if due {
                clock.advance(REPORT_EVERY);
            }
            app.mark_finished(true).await;

            assert_eq!(app.screen().notice(), None, "{due}");
            assert_eq!(
                abs.item_progress(&user, &episode).await,
                Some((30.0, true)),
                "{due}"
            );
            assert_eq!(ends_sent(&log).await, ends + 1, "{due}");
            clock.advance(REPORT_EVERY * 3);
            assert_eq!(ends_sent(&log).await, ends + 1, "{due}");
            assert_eq!(
                abs.item_progress(&user, &episode).await,
                Some((30.0, true)),
                "{due}"
            );
        }
    });
}

/// As [`an_end_waiting_for_the_bridge_lands_before_a_mark`], playing the Item on a Group: the
/// Group starts where the phone stopped, and the end never lands while it plays.
#[test]
fn an_end_waiting_for_the_bridge_lands_before_a_group_starts() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let (bridge, abs) = bridge_with_household(&household);
    let (front, log, down) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let episode = abs.seeded().episode(1);
        for due in [false, true] {
            let user = abs.new_user().await;
            let Phone {
                mut app, player, ..
            } = on_episode_through(&front, &user, &clock, &abs, 1).await;
            stopped_back_at_30_while_down(&mut app, &player, &clock, &abs, &user, &down).await;
            let ends = ends_sent(&log).await;

            down.store(false, Ordering::SeqCst);
            if due {
                clock.advance(REPORT_EVERY);
            }
            app.open_play_on().await;
            app.play_on(kitchen.uuid()).await;

            assert_eq!(
                app.screen().notice(),
                Some(&Notice::PlayingOn("Kitchen".to_owned())),
                "{due}"
            );
            assert_eq!(
                household.position(&kitchen),
                Duration::from_secs(30),
                "{due}"
            );
            assert_eq!(ends_sent(&log).await, ends + 1, "{due}");
            clock.advance(REPORT_EVERY * 3);
            assert_eq!(ends_sent(&log).await, ends + 1, "{due}");
            assert_eq!(
                abs.item_progress(&user, &episode).await,
                Some((30.0, false)),
                "{due}"
            );
            assert_eq!(household.transport_state(&kitchen), "PLAYING", "{due}");
        }
    });
}

/// The player fails at 40 with the Bridge there, and the end's Progress write hangs at the
/// Library Server on its first attempt; the App is back on the Item screen. Release the hold
/// with [`release_after_quiet`].
async fn failed_at_40_with_its_end_held(
    front: &str,
    home: &str,
    library_log: &ProxyLog,
    stall: &AtomicBool,
    user: &AbsUser,
    clock: &ManualClock,
    abs: &Audiobookshelf,
) -> Phone {
    let episode = abs.seeded().episode(1);
    let mut phone = on_episode_of(front, home, user, clock, abs, 1).await;
    phone.app.play_on_phone().await;
    clock.advance(REPORT_EVERY);
    progress_becomes(abs, user, &episode, (30.0, false)).await;
    clock.advance(Duration::from_secs(10));
    let writes = requests(library_log, "PATCH /api/me/progress/");
    stall.store(true, Ordering::SeqCst);
    phone.events.send(PlayerEvent::Failed).unwrap();
    eventually(
        "the end's Progress write reached the Library Server",
        || requests(library_log, "PATCH /api/me/progress/") == writes + 1,
    )
    .await;
    phone.app.go_back();
    phone
}

/// The player fails with the Bridge there, and the person marks the Item Finished while the
/// end's Progress write still hangs on its first attempt: the end lands first, once, and
/// never over the mark.
#[test]
fn an_end_on_its_first_attempt_lands_before_a_mark() {
    let abs = Audiobookshelf::shared();
    let (home, library_log, stall) = progress_stalling_proxy(&abs);
    let bridge = TestBridge::start(&named_library_server_toml(&home, "Home"));
    let (front, log, _) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone { mut app, .. } = failed_at_40_with_its_end_held(
            &front,
            &home,
            &library_log,
            &stall,
            &user,
            &clock,
            &abs,
        )
        .await;

        let held = requests(&library_log, "PATCH /api/me/progress/");
        tokio::join!(app.mark_finished(true), async {
            tokio::time::sleep(QUIET).await;
            assert_eq!(
                requests(&library_log, "PATCH /api/me/progress/"),
                held,
                "the mark waited for the end"
            );
            stall.store(false, Ordering::SeqCst);
        });

        assert_eq!(app.screen().notice(), None);
        assert_eq!(abs.item_progress(&user, &episode).await, Some((40.0, true)));
        clock.advance(REPORT_EVERY * 3);
        assert_eq!(ends_sent(&log).await, 1);
        assert_eq!(abs.item_progress(&user, &episode).await, Some((40.0, true)));
    });
}

/// As [`an_end_on_its_first_attempt_lands_before_a_mark`], playing the Item on a Group: the
/// Group starts where the phone failed, and the end never lands while it plays.
#[test]
fn an_end_on_its_first_attempt_lands_before_a_group_starts() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let abs = Audiobookshelf::shared();
    let (home, library_log, stall) = progress_stalling_proxy(&abs);
    let bridge = TestBridge::start(&home_with_sonos_toml(&home, household.ssdp()));
    let (front, log, _) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone { mut app, .. } = failed_at_40_with_its_end_held(
            &front,
            &home,
            &library_log,
            &stall,
            &user,
            &clock,
            &abs,
        )
        .await;

        app.open_play_on().await;
        tokio::join!(app.play_on(kitchen.uuid()), release_after_quiet(&stall));

        assert_eq!(
            app.screen().notice(),
            Some(&Notice::PlayingOn("Kitchen".to_owned()))
        );
        assert_eq!(household.position(&kitchen), Duration::from_secs(40));
        clock.advance(REPORT_EVERY * 3);
        assert_eq!(ends_sent(&log).await, 1);
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((40.0, false))
        );
        assert_eq!(household.transport_state(&kitchen), "PLAYING");
    });
}

/// The end still can't reach the Bridge though the rest does: marking the Item, or playing it
/// on a Group, says the Bridge can't be reached and does nothing, so the end can't land over
/// it later. The end keeps waiting; once it lands, both work.
#[test]
fn a_mark_or_group_start_waits_for_an_end_that_cant_reach_the_bridge() {
    let (household, _) = Household::with_manual_clock();
    let kitchen = household.add_player("Kitchen");
    let (bridge, abs) = bridge_with_household(&household);
    let (front, log, down, ends_down) = bridge_dropping_ends(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, player, ..
        } = on_episode_through(&front, &user, &clock, &abs, 1).await;
        stopped_back_at_30_while_down(&mut app, &player, &clock, &abs, &user, &down).await;
        let ends = ends_sent(&log).await;
        ends_down.store(true, Ordering::SeqCst);
        down.store(false, Ordering::SeqCst);

        app.mark_finished(true).await;
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::BridgeUnreachable))
        );
        app.open_play_on().await;
        app.play_on(kitchen.uuid()).await;
        assert!(
            matches!(app.screen(), Screen::PlayOn { .. }),
            "{:?}",
            app.screen()
        );
        assert_eq!(
            app.screen().notice(),
            Some(&Notice::Api(ApiError::BridgeUnreachable))
        );
        assert_eq!(household.uri(&kitchen), None);
        assert_eq!(ends_sent(&log).await, ends + 2);
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((60.0, false))
        );

        // Still waiting: it lands on the timer, then the Group starts where it stopped.
        ends_down.store(false, Ordering::SeqCst);
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;
        assert_eq!(ends_sent(&log).await, ends + 3);
        app.play_on(kitchen.uuid()).await;
        assert_eq!(household.position(&kitchen), Duration::from_secs(30));
        assert_eq!(ends_sent(&log).await, ends + 3);
    });
}

/// Between the App and `bridge`: drops every call while the first flag is set, and only Local
/// ends while the second is.
fn bridge_dropping_ends(
    bridge: &TestBridge,
) -> (String, ProxyLog, Arc<AtomicBool>, Arc<AtomicBool>) {
    let down = Arc::new(AtomicBool::new(false));
    let ends_down = Arc::new(AtomicBool::new(false));
    let (all, ends_only) = (Arc::clone(&down), Arc::clone(&ends_down));
    let bridge_address = bridge.url().strip_prefix("http://").unwrap();
    let (front, log) = proxy_answering(bridge_address, move |_, request| {
        let end = request.starts_with(b"POST /api/local/end ");
        (all.load(Ordering::SeqCst) || end && ends_only.load(Ordering::SeqCst))
            .then_some(b"".as_slice())
    });
    (front, log, down, ends_down)
}

/// Asserts the Item screen shows the Bridge out of reach, and nothing plays on the phone.
fn refused_for_the_bridge(app: &App, player: &FakePlayer) {
    assert!(
        matches!(
            app.screen(),
            Screen::Item {
                notice: Some(Notice::Api(ApiError::BridgeUnreachable)),
                ..
            }
        ),
        "{:?}",
        app.screen()
    );
    assert_eq!(player.media(), None);
    assert_eq!(app.local_status(), None);
}

/// "Play on this phone" while the end of its Item's Local playback reaches every call but the
/// end: nothing starts, as the start would replace the Local session the end is for; the end
/// keeps waiting, lands on the timer, and the next play goes on from where it stopped.
#[test]
fn play_on_this_phone_waits_for_an_end_that_cant_reach_the_bridge() {
    let (bridge, abs, _) = bridge_with_abs();
    let (front, log, down, ends_down) = bridge_dropping_ends(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, player, ..
        } = on_episode_through(&front, &user, &clock, &abs, 1).await;
        stopped_back_at_30_while_down(&mut app, &player, &clock, &abs, &user, &down).await;
        let ends = ends_sent(&log).await;
        let starts = requests(&log, "POST /api/local/start ");
        ends_down.store(true, Ordering::SeqCst);
        down.store(false, Ordering::SeqCst);

        app.play_on_phone().await;
        refused_for_the_bridge(&app, &player);
        assert_eq!(ends_sent(&log).await, ends + 1);
        assert_eq!(requests(&log, "POST /api/local/start "), starts);
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((60.0, false))
        );

        ends_down.store(false, Ordering::SeqCst);
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;
        assert_eq!(ends_sent(&log).await, ends + 2);
        app.play_on_phone().await;
        assert!(
            matches!(app.screen(), Screen::NowPlaying { notice: None }),
            "{:?}",
            app.screen()
        );
        assert_eq!(player.media().map(|media| media.start_at), Some(30.0));
        assert_eq!(ends_sent(&log).await, ends + 2);
    });
}

/// "Play on this phone" on another Item while one plays, and only its end can't reach the
/// Bridge: the one playing stops, but the other doesn't start, as it would replace the Local
/// session the end is for; the end lands on the timer, then the other Item plays.
#[test]
fn play_on_this_phone_of_another_item_waits_for_the_end_of_the_one_playing() {
    let (bridge, abs, _) = bridge_with_abs();
    let (front, log, down, ends_down) = bridge_dropping_ends(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let (first, other) = (abs.seeded().episode(1), abs.seeded().episode(2));
        let Phone {
            mut app, player, ..
        } = on_episode_through(&front, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &first, (30.0, false)).await;
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &first, (60.0, false)).await;
        // Back to 30, playing, while nothing reaches the Bridge.
        down.store(true, Ordering::SeqCst);
        app.skip_local(LocalSkip::Back15).await;
        app.skip_local(LocalSkip::Back15).await;
        let ends = ends_sent(&log).await;
        let starts = requests(&log, "POST /api/local/start ");
        ends_down.store(true, Ordering::SeqCst);
        down.store(false, Ordering::SeqCst);

        open_episode(&mut app, &abs, 2).await;
        app.play_on_phone().await;
        refused_for_the_bridge(&app, &player);
        assert_eq!(ends_sent(&log).await, ends + 1);
        assert_eq!(requests(&log, "POST /api/local/start "), starts);
        assert_eq!(abs.item_progress(&user, &first).await, Some((60.0, false)));
        assert_eq!(abs.item_progress(&user, &other).await, None);

        ends_down.store(false, Ordering::SeqCst);
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &first, (30.0, false)).await;
        assert_eq!(ends_sent(&log).await, ends + 2);
        app.play_on_phone().await;
        assert!(
            matches!(app.screen(), Screen::NowPlaying { notice: None }),
            "{:?}",
            app.screen()
        );
        assert_eq!(app.local_status().map(|status| status.item), Some(other));
        assert_eq!(player.media().map(|media| media.start_at), Some(0.0));
        assert_eq!(ends_sent(&log).await, ends + 2);
    });
}

/// The session token `request` goes out with.
fn bearer(request: &[u8]) -> String {
    String::from_utf8_lossy(request)
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .starts_with("authorization:")
                .then(|| line["authorization:".len()..].trim().to_owned())
        })
        .unwrap_or_default()
}

/// The person's end waits for the Bridge while a save ends a session `log_in` replaced: one
/// due while that takes the replaced session's token waits, then goes out with the selected
/// session's, which stays logged in.
#[test]
fn an_end_due_while_a_replaced_session_ends_goes_out_as_the_selected_session() {
    let (bridge, abs, _) = bridge_with_abs();
    let down = Arc::new(AtomicBool::new(false));
    let sent_as = Arc::new(Mutex::new(Vec::new()));
    let (dropped, noted) = (Arc::clone(&down), Arc::clone(&sent_as));
    let bridge_address = bridge.url().strip_prefix("http://").unwrap();
    // Between the App and the Bridge: ending a session takes a second; notes the token of
    // every Local end, and drops Local reports and ends while `down`.
    let (front, log) = proxy_answering(bridge_address, move |_, request| {
        if request.starts_with(b"POST /api/logout ") {
            std::thread::sleep(Duration::from_secs(1));
        }
        let end = request.starts_with(b"POST /api/local/end ");
        if end {
            noted.lock().unwrap().push(bearer(request));
        }
        let local = end || request.starts_with(b"POST /api/local/report ");
        (local && dropped.load(Ordering::SeqCst)).then_some(b"".as_slice())
    });
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, player, ..
        } = device.launch_playing(&clock).await;
        app.submit_bridge_url(&front).await;
        app.log_in(abs.base_url(), ApiKey::new(&user.api_key.key))
            .await;
        let replaced = session(&app);
        device.fail_saves.store(true, Ordering::SeqCst);
        log_in_elsewhere(&mut app, abs.base_url(), &user).await;
        device.fail_saves.store(false, Ordering::SeqCst);
        let current = session(&app);
        open_episode(&mut app, &abs, 1).await;
        stopped_back_at_30_while_down(&mut app, &player, &clock, &abs, &user, &down).await;
        let ends = ends_sent(&log).await;

        tokio::join!(app.set_language(LanguageChoice::German), async {
            eventually("the replaced session is being ended", || {
                requests(&log, "POST /api/logout ") == 1
            })
            .await;
            // Sent once more before, still in vain.
            assert_eq!(requests(&log, "POST /api/local/end "), ends + 1);
            down.store(false, Ordering::SeqCst);
            clock.advance(REPORT_EVERY);
            assert_eq!(ends_sent(&log).await, ends + 1);
        });

        // Once the selected session's token is back, without waiting for the timer.
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;
        assert_eq!(ends_sent(&log).await, ends + 2);
        let current_token = current.token.expose().to_owned();
        assert!(
            sent_as
                .lock()
                .unwrap()
                .iter()
                .all(|token| *token == format!("Bearer {current_token}")),
            "an end went out as another session"
        );
        assert_eq!(session(&app).token.expose(), current_token);
        assert_eq!(bridge.api().current_user(&current).await, current.user);
        assert_eq!(
            bridge.api().current_user_error(&replaced).await.1,
            ApiError::SessionInvalid
        );
        assert!(!app.local_halted());
    });
}

/// The Bridge takes the end, but its answer is lost on the way back: tried again, the Bridge
/// finds that Local session ended and writes nothing more; the App takes it as done.
#[test]
fn an_end_whose_answer_was_lost_is_done_once_and_quietly() {
    let (bridge, abs, abs_url, abs_log) = bridge_behind_logging_proxy();
    let lose = Arc::new(AtomicBool::new(false));
    let lost = Arc::clone(&lose);
    let bridge_address = bridge.url().strip_prefix("http://").unwrap();
    let target = bridge_address.to_owned();
    // Between the App and the Bridge: passes an end on, and drops its answer once if `lose`.
    let (front, log) = proxy_answering(bridge_address, move |_, request| {
        (request.starts_with(b"POST /api/local/end ") && lost.swap(false, Ordering::SeqCst)).then(
            || {
                forward(&target, request);
                b"".as_slice()
            },
        )
    });
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, player, ..
        } = on_episode_of(&front, &abs_url, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;
        clock.advance(Duration::from_secs(10));

        lose.store(true, Ordering::SeqCst);
        app.stop_local().await;
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((40.0, false))
        );
        let writes = progress_writes(&abs_log).await;

        clock.advance(REPORT_EVERY);
        assert_eq!(ends_sent(&log).await, 2);
        clock.advance(REPORT_EVERY * 2);
        assert_eq!(ends_sent(&log).await, 2);
        assert_eq!(progress_writes(&abs_log).await, writes);
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((40.0, false))
        );
        assert!(!app.local_halted());

        app.play_on_phone().await;
        assert_eq!(app.screen(), &Screen::NowPlaying { notice: None });
        assert_eq!(player.media().map(|media| media.start_at), Some(40.0));
    });
}

/// An end that couldn't reach the Bridge belongs to its session: logging out, logging in as
/// someone else on the same Library Server, or switching to another one, also while it is
/// being tried again, waits for that try, sends it once more as that session, and drops it if
/// that fails too; never sent as the session after.
#[test]
fn leaving_the_session_drops_an_end_waiting_for_the_bridge() {
    let (bridge, abs, second) = bridge_with_two_library_servers();
    let down = Arc::new(AtomicBool::new(false));
    let hold = Arc::new(AtomicBool::new(false));
    let sent_as = Arc::new(Mutex::new(Vec::new()));
    let (dropped, held, noted) = (Arc::clone(&down), Arc::clone(&hold), Arc::clone(&sent_as));
    let bridge_address = bridge.url().strip_prefix("http://").unwrap();
    // Between the App and the Bridge: notes the token of every Local end and holds it while
    // `hold`; drops Local playback's reports and ends while `down`.
    let (front, log) = proxy_answering(bridge_address, move |_, request| {
        let end = request.starts_with(b"POST /api/local/end ");
        if end {
            noted.lock().unwrap().push(bearer(request));
            while held.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let local = end || request.starts_with(b"POST /api/local/report ");
        (local && dropped.load(Ordering::SeqCst)).then_some(b"".as_slice())
    });
    let clock = ManualClock::new();
    run(async || {
        let episode = abs.seeded().episode(1);
        for (change, in_flight) in ["log out", "log in as another", "switch"]
            .into_iter()
            .flat_map(|change| [(change, false), (change, true)])
        {
            let (user, other) = (abs.new_user().await, abs.new_user().await);
            let Phone {
                mut app, player, ..
            } = on_episode_through(&front, &user, &clock, &abs, 1).await;
            if change == "switch" {
                log_in_elsewhere(&mut app, &second, &other).await;
                app.open_settings();
                app.switch_to(abs.base_url()).await;
                open_episode(&mut app, &abs, 1).await;
            }
            stopped_back_at_30_while_down(&mut app, &player, &clock, &abs, &user, &down).await;
            let token = format!("Bearer {}", session(&app).token.expose());
            let ends = ends_sent(&log).await;
            sent_as.lock().unwrap().clear();

            let leave = async {
                match change {
                    "log out" => {
                        app.open_settings();
                        app.log_out().await;
                        app.log_in(abs.base_url(), ApiKey::new(&other.api_key.key))
                            .await;
                    }
                    "log in as another" => {
                        log_in_elsewhere(&mut app, abs.base_url(), &other).await;
                    }
                    _ => {
                        app.open_settings();
                        app.switch_to(&second).await;
                    }
                }
            };
            if in_flight {
                hold.store(true, Ordering::SeqCst);
                clock.advance(REPORT_EVERY);
                eventually("a retry on its way", || {
                    requests(&log, "POST /api/local/end ") == ends + 1
                })
                .await;
                tokio::join!(leave, async {
                    // Nothing more goes out while it is on its way.
                    assert_eq!(ends_sent(&log).await, ends + 1, "{change}");
                    hold.store(false, Ordering::SeqCst);
                });
            } else {
                leave.await;
            }
            assert_on_home(&app);
            let sent = ends + 1 + usize::from(in_flight);
            assert_eq!(ends_sent(&log).await, sent, "{change} {in_flight}");

            down.store(false, Ordering::SeqCst);
            clock.advance(REPORT_EVERY * 3);
            assert_eq!(ends_sent(&log).await, sent, "{change} {in_flight}");
            assert_eq!(
                *sent_as.lock().unwrap(),
                vec![token; sent - ends],
                "{change} {in_flight}"
            );
            assert_eq!(
                abs.item_progress(&user, &episode).await,
                Some((60.0, false)),
                "{change} {in_flight}"
            );
            assert_eq!(
                abs.item_progress(&other, &episode).await,
                None,
                "{change} {in_flight}"
            );
        }
    });
}

/// Only an end that couldn't reach the Bridge is tried again: one the Library Server failed,
/// or one finding its Local session gone, is said and done.
#[test]
fn an_end_the_bridge_answered_is_not_sent_again() {
    let (bridge, abs, abs_url, failing) = bridge_behind_proxy();
    let bridge_address = bridge.url().strip_prefix("http://").unwrap();
    // Between the App and the Bridge, to see what the App sends.
    let (front, log) = proxy(bridge_address, |_, _| false);
    let clock = ManualClock::new();
    run(async || {
        let episode = abs.seeded().episode(1);
        for error in [ApiError::LibraryServerUnreachable, ApiError::NoLocalSession] {
            let user = abs.new_user().await;
            let Phone { mut app, .. } =
                on_episode_of(&front, &abs_url, &user, &clock, &abs, 1).await;
            app.play_on_phone().await;
            clock.advance(Duration::from_secs(10));
            match error {
                ApiError::LibraryServerUnreachable => {
                    *failing.lock().unwrap() = Some("PATCH /api/me/progress/");
                }
                _ => {
                    bridge
                        .api()
                        .start_local(&session(&app), &abs.seeded().episode(0))
                        .await;
                }
            }
            let ends = ends_sent(&log).await;
            app.stop_local().await;
            *failing.lock().unwrap() = None;
            assert!(
                matches!(
                    app.screen(),
                    Screen::Item { notice: Some(Notice::Api(shown)), .. } if *shown == error
                ),
                "{:?}",
                app.screen()
            );

            clock.advance(REPORT_EVERY * 3);
            assert_eq!(ends_sent(&log).await, ends + 1, "{error:?}");
            assert_eq!(abs.item_progress(&user, &episode).await, None, "{error:?}");
            assert!(!app.local_halted(), "{error:?}");
        }
    });
}

/// A position waiting for the Bridge is only ever sent for the Local playback it was taken
/// in: playing another Item forgets it.
#[test]
fn a_position_waiting_for_the_bridge_ends_with_its_local_playback() {
    let (bridge, abs, _) = bridge_with_abs();
    let (front, log, down) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let (episode, next) = (abs.seeded().episode(1), abs.seeded().episode(0));
        let Phone { mut app, .. } = on_episode_through(&front, &user, &clock, &abs, 1).await;

        // Another Item played after a pause the Bridge didn't get: the pause's own retry,
        // due before the new Item's first report, never goes out.
        app.play_on_phone().await;
        clock.advance(Duration::from_secs(10));
        down.store(true, Ordering::SeqCst);
        app.toggle_local().await;
        let tried = reports_sent(&log).await;
        down.store(false, Ordering::SeqCst);
        clock.advance(Duration::from_secs(5));
        app.go_back();
        open_episode(&mut app, &abs, 0).await;
        app.play_on_phone().await;
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((10.0, false))
        );
        clock.advance(REPORT_EVERY - Duration::from_secs(5));
        assert_eq!(reports_sent(&log).await, tried);
        assert_eq!(abs.item_progress(&user, &next).await, None);
        clock.advance(Duration::from_secs(5));
        progress_becomes(&abs, &user, &next, (30.0, false)).await;
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((10.0, false))
        );
    });
}

/// The Bridge is lost while a pause's report is on its way, and back before the skip after it
/// goes out: the skip's position lands, and the pause's, though it couldn't reach the Bridge,
/// is never sent again.
#[test]
fn a_report_lost_behind_a_newer_one_is_not_sent_again() {
    let (bridge, abs, _) = bridge_with_abs();
    let (hold, lose) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let (held, lost) = (Arc::clone(&hold), Arc::clone(&lose));
    let bridge_address = bridge.url().strip_prefix("http://").unwrap();
    // Between the App and the Bridge: holds a report while `hold` is set, then drops it once
    // if `lose` is.
    let (front, log) = proxy_answering(bridge_address, move |_, request| {
        if !request.starts_with(b"POST /api/local/report ") {
            return None;
        }
        while held.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
        lost.swap(false, Ordering::SeqCst).then_some(b"".as_slice())
    });
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone { mut app, .. } = on_episode_through(&front, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;
        clock.advance(Duration::from_secs(10));
        hold.store(true, Ordering::SeqCst);
        lose.store(true, Ordering::SeqCst);
        app.toggle_local().await;
        eventually("the pause's report is on its way", || {
            requests(&log, "POST /api/local/report ") == 2
        })
        .await;
        app.skip_local(LocalSkip::Back15).await;
        hold.store(false, Ordering::SeqCst);

        progress_becomes(&abs, &user, &episode, (25.0, false)).await;
        assert_eq!(reports_sent(&log).await, 3);
        clock.advance(REPORT_EVERY * 2);
        assert_eq!(reports_sent(&log).await, 3);
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((25.0, false))
        );
        assert_eq!(app.now_playing_notice(), None);
    });
}

/// A pause's report fails for want of the Bridge; once it is back, a skip while still paused
/// lands, and the pause's older position is not tried again over it.
#[test]
fn a_paused_skip_after_the_bridge_is_back_is_not_overwritten_by_the_retry() {
    let (bridge, abs, _) = bridge_with_abs();
    let (front, log, down) = bridge_behind_outage(&bridge);
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, player, ..
        } = on_episode_through(&front, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;

        clock.advance(Duration::from_secs(10));
        down.store(true, Ordering::SeqCst);
        app.toggle_local().await;
        eventually("the pause's report couldn't reach the Bridge", || {
            app.local_status()
                .is_some_and(|status| status.report_failed == Some(ApiError::BridgeUnreachable))
        })
        .await;
        down.store(false, Ordering::SeqCst);

        assert!(!player.playing());
        app.skip_local(LocalSkip::Back15).await;
        progress_becomes(&abs, &user, &episode, (25.0, false)).await;
        assert_eq!(reports_sent(&log).await, 3);

        clock.advance(REPORT_EVERY * 2);
        assert_eq!(reports_sent(&log).await, 3);
        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((25.0, false))
        );
        assert!(!player.playing());
    });
}

/// A report the Bridge answers with the Local session gone stops playback here, and the App
/// says why: on Now playing for `no_local_session`; at Login, the session forgotten, for
/// `session_invalid` and `api_key_rejected`. Whichever reported it: the timer, the lock
/// screen, a button.
#[test]
fn a_report_finding_the_local_session_gone_stops_playback_and_says_why() {
    let (bridge, abs, _) = bridge_with_abs();
    let clock = ManualClock::new();
    run(async || {
        for gone in [
            ApiError::NoLocalSession,
            ApiError::SessionInvalid,
            ApiError::ApiKeyRejected,
        ] {
            let user = abs.new_user().await;
            let Phone {
                mut app,
                player,
                events,
            } = on_episode_with_player(
                &Device::new(),
                &bridge,
                abs.base_url(),
                &user,
                &clock,
                &abs,
                1,
            )
            .await;
            app.play_on_phone().await;
            let stream = player.media().unwrap().url;
            let held = session(&app);
            match gone {
                // Another start in the same session replaces it; the timer reports.
                ApiError::NoLocalSession => {
                    bridge
                        .api()
                        .start_local(&held, &abs.seeded().episode(0))
                        .await;
                    clock.advance(Duration::from_secs(30));
                }
                // Logged out elsewhere; the lock screen pauses.
                ApiError::SessionInvalid => {
                    bridge.api().logout(&held).await;
                    clock.advance(Duration::from_secs(3));
                    events.send(PlayerEvent::Pause).unwrap();
                }
                // The key deleted; a button skips.
                _ => {
                    abs.delete_api_key(&user.api_key).await;
                    app.skip_local(LocalSkip::Forward30).await;
                }
            }

            eventually("Local playback stopped", || app.local_halted()).await;
            assert_eq!(player.media(), None, "{gone}");
            assert_eq!(app.local_status(), None, "{gone}");
            assert_eq!(status_of(&bridge, &stream).await, 404, "{gone}");
            app.show_local_halted().await;
            assert!(!app.local_halted());
            match gone {
                ApiError::NoLocalSession => {
                    assert_eq!(
                        app.screen(),
                        &Screen::NowPlaying {
                            notice: Some(Notice::Api(gone))
                        }
                    );
                    assert!(app.session().is_some());
                }
                gone => {
                    assert!(
                        matches!(
                            app.screen(),
                            Screen::Login { notice: Some(Notice::Api(shown)), .. } if *shown == gone
                        ),
                        "{:?}",
                        app.screen()
                    );
                    assert!(app.session().is_none(), "{gone}");
                }
            }
        }
    });
}

/// The player failing writes where it was, ends the Local session, and says so.
#[test]
fn a_failing_player_ends_local_playback_and_says_why() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app,
            player,
            events,
        } = on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        let stream = player.media().unwrap().url;

        clock.advance(Duration::from_secs(14));
        events.send(PlayerEvent::Failed).unwrap();

        progress_becomes(&abs, &user, &episode, (14.0, false)).await;
        eventually("Local playback stopped", || app.local_halted()).await;
        assert_eq!(player.media(), None);
        assert_eq!(app.local_status(), None);
        assert_eq!(status_of(&bridge, &stream).await, 404);
        app.show_local_halted().await;
        assert_eq!(
            app.screen(),
            &Screen::NowPlaying {
                notice: Some(Notice::LocalPlayerFailed)
            }
        );
    });
}

/// A player failure the App hasn't said yet isn't said on the next Item's Now playing: the
/// Item it was about no longer plays.
#[test]
fn a_player_failure_not_yet_shown_isnt_said_on_the_next_item() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let Phone {
            mut app,
            player,
            events,
        } = on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        events.send(PlayerEvent::Failed).unwrap();
        eventually("Local playback stopped", || app.local_halted()).await;

        app.go_back();
        open_episode(&mut app, &abs, 0).await;
        app.play_on_phone().await;

        assert_eq!(app.screen(), &Screen::NowPlaying { notice: None });
        assert!(!app.local_halted());
        assert_eq!(
            player.media().map(|media| media.title),
            Some("Episode 1".into())
        );
    });
}

/// Stop with a Library Server that fails the last write still stops: back to the Item, the
/// failure shown, the player and the stream done.
#[test]
fn a_stop_whose_write_fails_still_stops_and_says_why() {
    let (bridge, abs, proxy, failing) = bridge_behind_proxy();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, &proxy, &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        let stream = player.media().unwrap().url;

        *failing.lock().unwrap() = Some("PATCH /api/me/progress/");
        clock.advance(Duration::from_secs(8));
        app.stop_local().await;

        assert!(
            matches!(
                app.screen(),
                Screen::Item {
                    notice: Some(Notice::Api(ApiError::LibraryServerUnreachable)),
                    ..
                }
            ),
            "{:?}",
            app.screen()
        );
        assert_eq!(player.media(), None);
        assert_eq!(app.local_status(), None);
        assert_eq!(status_of(&bridge, &stream).await, 404);
        assert_eq!(abs.item_progress(&user, &episode).await, None);
    });
}

#[test]
fn a_start_that_fails_says_why_and_plays_nothing() {
    let (bridge, abs, proxy, failing) = bridge_behind_proxy();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, &proxy, &user, &clock, &abs, 0).await;
        let Screen::Item { item, .. } = app.screen().clone() else {
            unreachable!()
        };

        *failing.lock().unwrap() = Some("GET /api/items/");
        app.play_on_phone().await;

        assert_eq!(
            app.screen(),
            &Screen::Item {
                item,
                notice: Some(Notice::Api(ApiError::LibraryServerUnreachable)),
            }
        );
        assert_eq!(player.media(), None);
        assert_eq!(app.local_status(), None);
    });
}

#[test]
fn logging_out_ends_local_playback_with_its_position() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(2);
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 2).await;
        app.play_on_phone().await;
        let stream = player.media().unwrap().url;
        app.go_back();
        clock.advance(Duration::from_secs(9));

        app.open_settings();
        app.log_out().await;

        assert!(
            matches!(app.screen(), Screen::Login { .. }),
            "{:?}",
            app.screen()
        );
        assert_eq!(abs.item_progress(&user, &episode).await, Some((9.0, false)));
        assert_eq!(player.media(), None);
        assert_eq!(app.local_status(), None);
        assert_eq!(status_of(&bridge, &stream).await, 404);
    });
}

/// Logging in to another Library Server, or switching to one, ends Local playback first, as
/// the session that started it: its user's Progress written, its stream gone.
#[test]
fn logging_in_elsewhere_or_switching_ends_local_playback_as_its_own_session() {
    let (bridge, abs, second) = bridge_with_two_library_servers();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let (user, other) = (abs.new_user().await, abs.new_user().await);
        let episode = abs.seeded().episode(2);
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 2).await;
        app.play_on_phone().await;
        let stream = player.media().unwrap().url;
        clock.advance(Duration::from_secs(6));

        log_in_elsewhere(&mut app, &second, &other).await;

        assert_eq!(abs.item_progress(&user, &episode).await, Some((6.0, false)));
        assert_eq!(abs.item_progress(&other, &episode).await, None);
        assert_eq!(player.media(), None);
        assert_eq!(status_of(&bridge, &stream).await, 404);

        // Back on Home, playing again; then switching to Second.
        app.open_settings();
        app.switch_to(abs.base_url()).await;
        open_episode(&mut app, &abs, 2).await;
        app.play_on_phone().await;
        let stream = player.media().unwrap().url;
        clock.advance(Duration::from_secs(8));

        app.open_settings();
        app.switch_to(&second).await;

        assert_eq!(
            abs.item_progress(&user, &episode).await,
            Some((14.0, false))
        );
        assert_eq!(abs.item_progress(&other, &episode).await, None);
        assert_eq!(player.media(), None);
        assert_eq!(status_of(&bridge, &stream).await, 404);
    });
}

/// The Item ends while a report is on its way, and the person switches to another Library
/// Server: the end goes out first, as the session it belongs to, writing the end for its user;
/// the session switched to stays, without a word.
#[test]
fn an_end_on_its_way_goes_out_as_its_own_session_before_a_switch() {
    let abs = Audiobookshelf::shared();
    let (home, log, stall) = progress_stalling_proxy(&abs);
    let (second, _) = proxy(abs.address(), |_, _| false);
    let bridge = TestBridge::start(&format!(
        "{}{}",
        named_library_server_toml(&home, "Home"),
        named_library_server_toml(&second, "Second"),
    ));
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let (user, other) = (abs.new_user().await, abs.new_user().await);
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, events, ..
        } = on_episode_with_player(&device, &bridge, &home, &user, &clock, &abs, 1).await;
        log_in_elsewhere(&mut app, &second, &other).await;
        app.open_settings();
        app.switch_to(&home).await;
        open_episode(&mut app, &abs, 1).await;
        app.play_on_phone().await;
        report_held(&stall, &log, &clock).await;
        events.send(PlayerEvent::Ended).unwrap();
        eventually("Local playback ended", || app.local_status().is_none()).await;

        app.open_settings();
        tokio::join!(app.switch_to(&second), release_after_quiet(&stall));

        progress_becomes(&abs, &user, &episode, (900.0, true)).await;
        assert_eq!(abs.item_progress(&other, &episode).await, None);
        assert_on_home(&app);
        assert_eq!(
            app.session().map(StoredSession::library_server_url),
            Some(second.as_str())
        );
        tokio::time::sleep(QUIET).await;
        assert!(!app.local_halted());
    });
}

/// A report finds the key rejected, and the person switches to another Library Server before
/// the App said so: the session switched to stays, and nothing is said on it.
#[test]
fn a_halt_not_yet_shown_stays_with_its_session() {
    let (bridge, abs, second) = bridge_with_two_library_servers();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let (user, other) = (abs.new_user().await, abs.new_user().await);
        let Phone { mut app, .. } =
            on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 1).await;
        log_in_elsewhere(&mut app, &second, &other).await;
        app.open_settings();
        app.switch_to(abs.base_url()).await;
        open_episode(&mut app, &abs, 1).await;
        app.play_on_phone().await;
        abs.delete_api_key(&user.api_key).await;
        clock.advance(REPORT_EVERY);
        eventually("Local playback stopped", || app.local_halted()).await;

        app.open_settings();
        app.switch_to(&second).await;
        // As the UI's poll would.
        app.show_local_halted().await;

        assert_on_home(&app);
        let selected = session(&app);
        assert_eq!(selected.user, acting_on(&second, &other));
        assert_eq!(bridge.api().current_user(&selected).await, selected.user);
        assert_eq!(session(&device.launch().await), selected);
    });
}

/// A session `log_in` replaced isn't ended while the file may still hold it, nor while Local
/// playback runs, which would have its reports go out with that session's token for a moment;
/// once saved over, Stop ends it, without another save.
#[test]
fn a_replaced_session_ends_only_once_local_playback_does() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone { mut app, .. } =
            on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 1).await;
        let replaced = session(&app);
        device.fail_saves.store(true, Ordering::SeqCst);
        log_in_elsewhere(&mut app, abs.base_url(), &user).await;
        device.fail_saves.store(false, Ordering::SeqCst);
        open_episode(&mut app, &abs, 1).await;

        // Not saved over yet: Stop leaves it.
        app.play_on_phone().await;
        app.stop_local().await;
        assert_eq!(bridge.api().current_user(&replaced).await, replaced.user);

        app.play_on_phone().await;
        app.set_language(LanguageChoice::German).await;
        assert_eq!(app.screen(), &Screen::NowPlaying { notice: None });
        assert_eq!(bridge.api().current_user(&replaced).await, replaced.user);
        clock.advance(REPORT_EVERY);
        progress_becomes(&abs, &user, &episode, (30.0, false)).await;

        app.stop_local().await;
        assert_eq!(
            bridge.api().current_user_error(&replaced).await.1,
            ApiError::SessionInvalid
        );
        let current = session(&app);
        assert_eq!(bridge.api().current_user(&current).await, current.user);
    });
}

/// A session `log_in` replaced, saved over while Local playback runs, ends once the App says
/// why playback stopped on its own, with no save after it.
#[test]
fn a_replaced_session_ends_once_a_halt_is_shown() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let Phone {
            mut app, events, ..
        } = on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 1).await;
        let replaced = session(&app);
        device.fail_saves.store(true, Ordering::SeqCst);
        log_in_elsewhere(&mut app, abs.base_url(), &user).await;
        device.fail_saves.store(false, Ordering::SeqCst);
        open_episode(&mut app, &abs, 1).await;
        app.play_on_phone().await;
        // Saved over while Local playback runs: its end waits.
        app.set_language(LanguageChoice::German).await;
        assert_eq!(app.screen(), &Screen::NowPlaying { notice: None });
        // From here a save would end nothing: only the halt shown can.
        device.fail_saves.store(true, Ordering::SeqCst);

        events.send(PlayerEvent::Failed).unwrap();
        eventually("Local playback stopped", || app.local_halted()).await;
        assert_eq!(bridge.api().current_user(&replaced).await, replaced.user);
        app.show_local_halted().await;

        assert_eq!(
            app.screen(),
            &Screen::NowPlaying {
                notice: Some(Notice::LocalPlayerFailed)
            }
        );
        assert_eq!(
            bridge.api().current_user_error(&replaced).await.1,
            ApiError::SessionInvalid
        );
        let current = session(&app);
        assert_eq!(bridge.api().current_user(&current).await, current.user);
    });
}

/// A save that ends a replaced session while the end of the Item is still on its way waits for
/// that end first: the end goes out with the selected session's token, not with the replaced
/// one's for a moment.
#[test]
fn a_replaced_session_ends_only_after_an_end_on_its_way() {
    let abs = Audiobookshelf::shared();
    let (home, log, stall) = progress_stalling_proxy(&abs);
    let bridge = TestBridge::start(&named_library_server_toml(&home, "Home"));
    // Between the App and the Bridge: ending a session takes a second.
    let bridge_address = bridge.url().strip_prefix("http://").unwrap();
    let (front, front_log) = proxy_answering(bridge_address, |_, request| {
        if request.starts_with(b"POST /api/logout ") {
            std::thread::sleep(Duration::from_secs(1));
        }
        None
    });
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let episode = abs.seeded().episode(1);
        let Phone {
            mut app, events, ..
        } = device.launch_playing(&clock).await;
        app.submit_bridge_url(&front).await;
        app.log_in(&home, ApiKey::new(&user.api_key.key)).await;
        let replaced = session(&app);
        device.fail_saves.store(true, Ordering::SeqCst);
        log_in_elsewhere(&mut app, &home, &user).await;
        device.fail_saves.store(false, Ordering::SeqCst);
        open_episode(&mut app, &abs, 1).await;
        app.play_on_phone().await;
        report_held(&stall, &log, &clock).await;
        events.send(PlayerEvent::Ended).unwrap();
        eventually("Local playback ended", || app.local_status().is_none()).await;

        tokio::join!(app.set_language(LanguageChoice::German), async {
            tokio::time::sleep(QUIET).await;
            // The end is still held: no session may end before it went out.
            assert_eq!(requests(&front_log, "POST /api/logout "), 0);
            stall.store(false, Ordering::SeqCst);
        });

        progress_becomes(&abs, &user, &episode, (900.0, true)).await;
        assert_eq!(
            bridge.api().current_user_error(&replaced).await.1,
            ApiError::SessionInvalid
        );
        tokio::time::sleep(QUIET).await;
        assert!(!app.local_halted());
    });
}

#[test]
fn a_multi_file_book_offers_its_group_but_not_the_phone_and_leaves_the_episode_playing() {
    let (bridge, abs, _) = bridge_with_abs();
    let device = Device::new();
    let clock = ManualClock::new();
    run(async || {
        let user = abs.new_user().await;
        let Phone {
            mut app, player, ..
        } = on_episode_with_player(&device, &bridge, abs.base_url(), &user, &clock, &abs, 1).await;
        app.play_on_phone().await;
        let playing = app.local_status();
        assert!(playing.is_some());
        assert!(player.media().is_some());

        app.open_item(ItemId {
            library_item: abs.seeded().long_book.clone(),
            episode: None,
        })
        .await;
        assert!(app.can_play_on());
        assert!(!app.can_play_on_phone());
        // Even asked directly, the episode is not ended for a book the phone can't play.
        app.play_on_phone().await;
        assert_eq!(app.screen().notice(), None);
        assert!(app.local_status().is_some());
        assert!(player.media().is_some());
    });
}

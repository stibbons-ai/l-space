//! Rendering: one component per [`Screen`]. Every action goes through [`App`]; every string
//! the App shows comes from [`crate::i18n`] (Info.plist strings are the exception).

use std::sync::Arc;

use api::{
    ApiKey, EpisodeFilter, Group, Home, HomeEntry, Item, Library, LibraryEntry, LibraryServer,
    MAX_VOLUME, Skip, TransportState,
};
use dioxus::prelude::*;

use crate::flow::{App, Notice, Screen, offers_chapters, volume_step};
use crate::i18n::{self, LanguageChoice, Text};
use crate::local::{LocalSkip, Speed};
use crate::storage::FileStore;

const STYLE: &str = include_str!("../assets/app.css");

/// The App's root component.
pub fn root() -> Element {
    let app = use_signal(|| {
        let store = FileStore::in_data_dir().expect("the platform has an application data dir");
        let app = App::open(Arc::new(store), sys_locale::get_locale().as_deref());
        // Local playback only where the App has a player of its own.
        #[cfg(target_os = "ios")]
        let app = crate::ios::with_player(app);
        app
    });
    let busy = use_signal(|| false);
    use_hook(move || act(app, busy, async |app: &mut App| app.start().await));
    // Says why Local playback stopped on its own, once no other action runs.
    use_future(move || async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if !*busy.peek() && app.peek().local_halted() {
                act(app, busy, async |app: &mut App| {
                    app.show_local_halted().await
                });
            }
        }
    });

    let screen = app.read().screen().clone();
    let logged_in = app.read().session().is_some();
    let on_now_playing = matches!(screen, Screen::NowPlaying { .. });
    rsx! {
        document::Title { {app.read().text(Text::AppName)} }
        style { {STYLE} }
        main {
            if logged_in && !on_now_playing && app.read().local_status().is_some() {
                NowPlayingBar { app, busy }
            }
            match screen {
                Screen::Starting => rsx! {
                    p { class: "status", {app.read().text(Text::Starting)} }
                },
                Screen::BridgeUrl { notice } => rsx! {
                    BridgeUrlScreen { app, busy, notice }
                },
                Screen::Login { library_servers, notice } => rsx! {
                    LoginScreen { app, busy, library_servers, notice }
                },
                Screen::Home { home, notice } => rsx! {
                    HomeScreen { app, busy, home, notice }
                },
                Screen::Libraries { libraries, notice } => rsx! {
                    LibrariesScreen { app, busy, libraries, notice }
                },
                Screen::Library { library, entries, notice } => rsx! {
                    LibraryScreen { app, busy, library, entries, notice }
                },
                Screen::Podcast { podcast, notice } => rsx! {
                    PodcastScreen { app, busy, podcast, notice }
                },
                Screen::Item { item, notice } => rsx! {
                    ItemScreen { app, busy, item, notice }
                },
                Screen::PlayOn { item, groups, from_start, notice } => rsx! {
                    PlayOnScreen { app, busy, item, groups, from_start, notice }
                },
                Screen::Groups { groups, notice } => rsx! {
                    GroupsScreen { app, busy, groups, notice }
                },
                Screen::Settings { notice } => rsx! {
                    SettingsScreen { app, busy, notice }
                },
                Screen::NowPlaying { .. } => rsx! {
                    NowPlayingScreen { app, busy }
                },
            }
        }
    }
}

/// Runs `action` on a copy of the App while `busy`, then shows the result.
fn act(mut app: Signal<App>, mut busy: Signal<bool>, action: impl AsyncFnOnce(&mut App) + 'static) {
    busy.set(true);
    spawn(async move {
        let mut next = app.peek().clone();
        action(&mut next).await;
        app.set(next);
        busy.set(false);
    });
}

#[component]
fn NoticeView(app: Signal<App>, notice: Option<Notice>) -> Element {
    let Some(notice) = notice else {
        return rsx! {};
    };
    let text = notice.text(app.read().language());
    if notice.is_success() {
        return rsx! {
            p { class: "notice done", role: "status", {text} }
        };
    }
    rsx! {
        p { class: "notice", role: "alert", {text} }
    }
}

#[component]
fn BridgeUrlScreen(app: Signal<App>, busy: Signal<bool>, notice: Option<Notice>) -> Element {
    let initial = use_hook(|| app.peek().bridge_url().unwrap_or_default().to_owned());
    let mut url = use_signal(|| initial.clone());
    // Re-renders only when emptiness flips, not on every keystroke.
    let url_empty = use_memo(move || url.read().trim().is_empty());
    let text = |text| app.read().text(text);
    rsx! {
        h1 { {text(Text::BridgeUrlTitle)} }
        p { {text(Text::BridgeUrlIntro)} }
        form {
            onsubmit: move |event| {
                event.prevent_default();
                let input = url();
                act(app, busy, async move |app: &mut App| app.submit_bridge_url(&input).await);
            },
            label {
                {text(Text::BridgeUrlLabel)}
                input {
                    // Not `url`: native validation would reject bare addresses such as
                    // `192.168.1.10:8080` before the flow can add `http://`. `url` also turned
                    // iOS autocorrection off, which a text input needs `autocorrect` for: a
                    // host name such as `clacks.lan` must not be "corrected".
                    r#type: "text",
                    inputmode: "url",
                    autocapitalize: "none",
                    autocorrect: "off",
                    autocomplete: "off",
                    spellcheck: false,
                    placeholder: "http://192.168.1.10:8080",
                    // Not bound to `url`: re-setting the value while typing drops keystrokes.
                    initial_value: "{initial}",
                    oninput: move |event| url.set(event.value()),
                }
            }
            NoticeView { app, notice }
            button {
                r#type: "submit",
                disabled: busy() || url_empty(),
                {text(if busy() { Text::Busy } else { Text::BridgeUrlConnect })}
            }
        }
    }
}

#[component]
fn LoginScreen(
    app: Signal<App>,
    busy: Signal<bool>,
    library_servers: Vec<LibraryServer>,
    notice: Option<Notice>,
) -> Element {
    let first = library_servers
        .first()
        .map(|server| server.base_url.clone());
    // `None` until the person picks one: the first listed.
    let mut picked = use_signal(|| None::<String>);
    // Only in this screen's state: it goes when the person leaves Login.
    let mut api_key = use_signal(String::new);
    let key_empty = use_memo(move || api_key.read().trim().is_empty());
    let text = |text| app.read().text(text);
    let bridge_url = app.read().bridge_url().unwrap_or_default().to_owned();
    let has_servers = !library_servers.is_empty();
    let (can_go_back, can_change_bridge_url) = {
        let app = app.read();
        (app.can_go_back(), app.can_change_bridge_url())
    };
    rsx! {
        // Opened from Settings, to log in to another Library Server.
        if can_go_back {
            BackButton { app, busy }
        }
        h1 { {text(Text::LoginTitle)} }
        form {
            onsubmit: move |event| {
                event.prevent_default();
                let Some(library_server) = picked().or_else(|| first.clone()) else {
                    return;
                };
                let key = ApiKey::new(api_key());
                act(app, busy, async move |app: &mut App| app.log_in(&library_server, key).await);
            },
            if has_servers {
                label {
                    {text(Text::LoginLibraryServer)}
                    select {
                        onchange: move |event| picked.set(Some(event.value())),
                        for server in library_servers {
                            option {
                                key: "{server.base_url}",
                                value: "{server.base_url}",
                                {server_label(&server)}
                            }
                        }
                    }
                }
                label {
                    {text(Text::LoginApiKey)}
                    input {
                        r#type: "password",
                        autocapitalize: "none",
                        autocomplete: "off",
                        spellcheck: false,
                        oninput: move |event| api_key.set(event.value()),
                    }
                }
                p { class: "hint", {text(Text::LoginApiKeyHint)} }
            } else if notice.is_none() {
                p { {text(Text::LoginNoLibraryServers)} }
            }
            NoticeView { app, notice }
            if has_servers {
                button {
                    r#type: "submit",
                    disabled: busy() || key_empty(),
                    {text(if busy() { Text::Busy } else { Text::LoginSubmit })}
                }
            } else {
                button {
                    r#type: "button",
                    disabled: busy(),
                    onclick: move |_| act(app, busy, async |app: &mut App| app.reload_library_servers().await),
                    {text(Text::Retry)}
                }
            }
        }
        SwitchList { app, busy }
        footer {
            dl {
                dt { {text(Text::Bridge)} }
                dd { "{bridge_url}" }
            }
            if can_change_bridge_url {
                button {
                    r#type: "button",
                    class: "secondary",
                    disabled: busy(),
                    onclick: move |_| app.write().change_bridge_url(),
                    {text(Text::LoginChangeBridge)}
                }
            }
        }
    }
}

/// How a Library Server is named: its display name, or its base URL without one.
fn server_label(server: &LibraryServer) -> &str {
    server.name.as_deref().unwrap_or(&server.base_url)
}

/// The Library Servers the person has a session on besides the selected one, each to switch
/// to without a login; nothing without any.
#[component]
fn SwitchList(app: Signal<App>, busy: Signal<bool>) -> Element {
    let sessions: Vec<_> = app
        .read()
        .other_sessions()
        .map(|session| {
            (
                session.library_server_url().to_owned(),
                server_label(&session.library_server).to_owned(),
                session.user.username.clone(),
            )
        })
        .collect();
    if sessions.is_empty() {
        return rsx! {};
    }
    rsx! {
        h2 { {app.read().text(Text::SwitchLibraryServer)} }
        ul { class: "entries",
            for (url, title, username) in sessions {
                EntryButton {
                    key: "{url}",
                    busy,
                    title,
                    detail: username,
                    onclick: move |_| {
                        let url = url.clone();
                        act(app, busy, async move |app: &mut App| app.switch_to(&url).await);
                    },
                }
            }
        }
    }
}

/// A button above the screen's title, in its `nav`, to move between screens.
#[component]
fn NavButton(busy: Signal<bool>, label: String, onclick: EventHandler<MouseEvent>) -> Element {
    rsx! {
        button {
            r#type: "button",
            class: "secondary",
            disabled: busy(),
            onclick: move |event| onclick.call(event),
            {label}
        }
    }
}

/// "Back" to the screen this one was opened from.
#[component]
fn BackButton(app: Signal<App>, busy: Signal<bool>) -> Element {
    rsx! {
        nav {
            NavButton {
                busy,
                label: app.read().text(Text::Back),
                onclick: move |_| app.write().go_back(),
            }
        }
    }
}

#[component]
fn HomeScreen(
    app: Signal<App>,
    busy: Signal<bool>,
    home: Option<Home>,
    notice: Option<Notice>,
) -> Element {
    let text = |text| app.read().text(text);
    rsx! {
        nav {
            NavButton {
                busy,
                label: text(Text::LibrariesTitle),
                onclick: move |_| act(app, busy, async |app: &mut App| app.open_libraries().await),
            }
            NavButton {
                busy,
                label: text(Text::GroupsTitle),
                onclick: move |_| act(app, busy, async |app: &mut App| app.open_groups().await),
            }
            NavButton {
                busy,
                label: text(Text::SettingsTitle),
                onclick: move |_| app.write().open_settings(),
            }
        }
        h1 { {text(Text::HomeTitle)} }
        NoticeView { app, notice }
        if let Some(home) = home {
            HomeList {
                app,
                busy,
                title: text(Text::HomeContinueListening),
                none: text(Text::HomeContinueListeningNone),
                entries: home.continue_listening,
            }
            HomeList {
                app,
                busy,
                title: text(Text::HomeLatestEpisodes),
                none: text(Text::HomeLatestEpisodesNone),
                entries: home.latest_episodes,
            }
        } else {
            // Home could not be read.
            button {
                r#type: "button",
                disabled: busy(),
                onclick: move |_| act(app, busy, async |app: &mut App| app.open_home().await),
                {text(Text::Retry)}
            }
        }
    }
}

/// One of Home's lists under its `title`, or `none` when it is empty; each row opens its
/// Item.
#[component]
fn HomeList(
    app: Signal<App>,
    busy: Signal<bool>,
    title: String,
    none: String,
    entries: Vec<HomeEntry>,
) -> Element {
    let language = app.read().language();
    rsx! {
        h2 { "{title}" }
        if entries.is_empty() {
            p { "{none}" }
        }
        ul { class: "entries",
            for entry in entries {
                EntryButton {
                    key: "{entry.id.library_item}/{entry.id.episode.as_deref().unwrap_or_default()}",
                    busy,
                    title: entry.title.clone(),
                    detail: i18n::home_entry_summary(language, &entry),
                    onclick: {
                        let id = entry.id.clone();
                        move |_| {
                            let id = id.clone();
                            act(app, busy, async move |app: &mut App| app.open_item(id).await);
                        }
                    },
                }
            }
        }
    }
}

#[component]
fn LibrariesScreen(
    app: Signal<App>,
    busy: Signal<bool>,
    libraries: Vec<Library>,
    notice: Option<Notice>,
) -> Element {
    let text = |text| app.read().text(text);
    rsx! {
        BackButton { app, busy }
        h1 { {text(Text::LibrariesTitle)} }
        NoticeView { app, notice }
        if libraries.is_empty() {
            p { {text(Text::LibrariesNone)} }
        }
        ul { class: "entries",
            for library in libraries {
                EntryButton {
                    key: "{library.id}",
                    busy,
                    title: library.name.clone(),
                    detail: text(library.kind.into()),
                    onclick: {
                        let library = library.clone();
                        move |_| {
                            let library = library.clone();
                            act(app, busy, async move |app: &mut App| app.open_library(library).await);
                        }
                    },
                }
            }
        }
    }
}

/// One row of a list: a Library, an audiobook or podcast, or an episode.
#[component]
fn EntryButton(
    busy: Signal<bool>,
    title: String,
    detail: Option<String>,
    onclick: EventHandler<MouseEvent>,
) -> Element {
    rsx! {
        li {
            button {
                r#type: "button",
                class: "entry",
                disabled: busy(),
                onclick: move |event| onclick.call(event),
                span { class: "title", "{title}" }
                if let Some(detail) = detail {
                    span { class: "detail", "{detail}" }
                }
            }
        }
    }
}

#[component]
fn LibraryScreen(
    app: Signal<App>,
    busy: Signal<bool>,
    library: Library,
    entries: Vec<LibraryEntry>,
    notice: Option<Notice>,
) -> Element {
    let text = |text| app.read().text(text);
    rsx! {
        BackButton { app, busy }
        h1 { "{library.name}" }
        NoticeView { app, notice }
        if entries.is_empty() {
            p { {text(Text::LibraryEmpty)} }
        }
        ul { class: "entries",
            for entry in entries {
                EntryButton {
                    key: "{entry.id}",
                    busy,
                    title: entry.title.clone(),
                    detail: entry.author.clone(),
                    onclick: {
                        let id = entry.id.clone();
                        move |_| {
                            let id = id.clone();
                            act(app, busy, async move |app: &mut App| app.open_entry(&id).await);
                        }
                    },
                }
            }
        }
    }
}

#[component]
fn PodcastScreen(
    app: Signal<App>,
    busy: Signal<bool>,
    podcast: api::Podcast,
    notice: Option<Notice>,
) -> Element {
    let text = |text| app.read().text(text);
    let language = app.read().language();
    let filter = podcast.filter;
    rsx! {
        BackButton { app, busy }
        h1 { "{podcast.title}" }
        if let Some(author) = &podcast.author {
            p { class: "byline", "{author}" }
        }
        div { class: "filters", role: "group",
            for option in EpisodeFilter::CHOICES {
                button {
                    key: "{option:?}",
                    r#type: "button",
                    class: if option == filter { "selected" } else { "" },
                    aria_pressed: option == filter,
                    disabled: busy(),
                    onclick: move |_| act(app, busy, async move |app: &mut App| app.filter_episodes(option).await),
                    {text(option.into())}
                }
            }
        }
        NoticeView { app, notice }
        if podcast.episodes.is_empty() {
            p { {text(Text::EpisodesNone)} }
        }
        ul { class: "entries",
            for episode in podcast.episodes {
                EntryButton {
                    key: "{episode.id}",
                    busy,
                    title: episode.title.clone(),
                    detail: i18n::episode_summary(language, &episode),
                    onclick: {
                        let id = episode.id.clone();
                        move |_| {
                            let id = id.clone();
                            act(app, busy, async move |app: &mut App| app.open_episode(&id).await);
                        }
                    },
                }
            }
        }
    }
}

#[component]
fn ItemScreen(app: Signal<App>, busy: Signal<bool>, item: Item, notice: Option<Notice>) -> Element {
    let text = |text| app.read().text(text);
    let language = app.read().language();
    let by = item.author.as_ref().or(item.podcast.as_ref());
    let finished = item
        .progress
        .as_ref()
        .is_some_and(|progress| progress.finished);
    rsx! {
        BackButton { app, busy }
        h1 { "{item.title}" }
        if let Some(by) = by {
            p { class: "byline", "{by}" }
        }
        NoticeView { app, notice }
        div { class: "actions",
            if app.read().can_play_on_phone() {
                button {
                    r#type: "button",
                    disabled: busy(),
                    onclick: move |_| act(app, busy, async |app: &mut App| app.play_on_phone().await),
                    {text(Text::PlayOnPhone)}
                }
            }
            if app.read().can_play_on() {
                button {
                    r#type: "button",
                    disabled: busy(),
                    onclick: move |_| act(app, busy, async |app: &mut App| app.open_play_on().await),
                    {text(Text::PlayOn)}
                }
                button {
                    r#type: "button",
                    disabled: busy(),
                    onclick: move |_| act(app, busy, async |app: &mut App| app.open_play_from_start().await),
                    {text(Text::PlayFromStart)}
                }
            }
            button {
                r#type: "button",
                disabled: busy(),
                onclick: move |_| act(app, busy, async move |app: &mut App| app.mark_finished(!finished).await),
                {text(if finished { Text::ItemMarkUnfinished } else { Text::ItemMarkFinished })}
            }
        }
        dl {
            for (label, value) in i18n::item_facts(language, &item) {
                dt { {text(label)} }
                dd { "{value}" }
            }
        }
        if let Some(description) = &item.description {
            p { class: "description", "{description}" }
        }
        if !item.chapters.is_empty() {
            h2 { {text(Text::ItemChapters)} }
            ol { class: "chapters",
                for (index, (title, start)) in i18n::chapter_rows(&item).into_iter().enumerate() {
                    li { key: "{index}",
                        span { class: "title", "{title}" }
                        span { class: "detail", "{start}" }
                    }
                }
            }
        }
    }
}

/// Picks the Group to play an Item on, at the person's Progress or `from_start`.
#[component]
fn PlayOnScreen(
    app: Signal<App>,
    busy: Signal<bool>,
    item: Item,
    groups: Vec<Group>,
    from_start: bool,
    notice: Option<Notice>,
) -> Element {
    let text = |text| app.read().text(text);
    rsx! {
        BackButton { app, busy }
        h1 { {text(if from_start { Text::PlayFromStart } else { Text::PlayOn })} }
        p { class: "byline", "{item.title}" }
        p { class: "detail", {text(Text::GroupsNormalSpeed)} }
        NoticeView { app, notice }
        if groups.is_empty() {
            p { {text(Text::GroupsNone)} }
        }
        ul { class: "entries",
            for group in groups {
                EntryButton {
                    key: "{group.id}",
                    busy,
                    title: group.name.clone(),
                    detail: member_names(&group),
                    onclick: {
                        let id = group.id.clone();
                        move |_| {
                            let id = id.clone();
                            act(app, busy, async move |app: &mut App| app.play_on(&id).await);
                        }
                    },
                }
            }
        }
    }
}

#[component]
fn GroupsScreen(
    app: Signal<App>,
    busy: Signal<bool>,
    groups: Vec<Group>,
    notice: Option<Notice>,
) -> Element {
    let text = |text| app.read().text(text);
    let language = app.read().language();
    // Nothing listed because the listing failed, not because there is nothing.
    let failed = groups.is_empty() && matches!(notice, Some(Notice::Api(_)));
    rsx! {
        nav {
            NavButton {
                busy,
                label: text(Text::HomeTitle),
                onclick: move |_| act(app, busy, async |app: &mut App| app.open_home().await),
            }
            NavButton {
                busy,
                label: text(if failed { Text::Retry } else { Text::GroupsRefresh }),
                onclick: move |_| act(app, busy, async |app: &mut App| app.open_groups().await),
            }
        }
        h1 { {text(Text::GroupsTitle)} }
        p { class: "detail", {text(Text::GroupsNormalSpeed)} }
        NoticeView { app, notice }
        if groups.is_empty() && !failed {
            p { {text(Text::GroupsNone)} }
        }
        ul { class: "groups",
            for group in groups {
                li { key: "{group.id}",
                    span { class: "title", "{group.name}" }
                    span { class: "detail", {member_names(&group)} }
                    span { class: "detail", {i18n::group_playback(language, &group)} }
                    if let Some(position) = i18n::group_position(&group) {
                        span { class: "detail", "{position}" }
                    }
                    GroupControls { app, busy, group }
                }
            }
        }
    }
}

/// A Group's controls: for its Handoff, Pause or Resume (by its state), 15 s back and 30 s
/// forward, and for an audiobook's, the previous and next chapter; its volume with a step down
/// and up, if it told one. All are off while any action runs, this Group's included.
#[component]
fn GroupControls(app: Signal<App>, busy: Signal<bool>, group: Group) -> Element {
    let text = |text| app.read().text(text);
    let language = app.read().language();
    let playing = matches!(
        group.state,
        Some(TransportState::Playing | TransportState::Transitioning)
    );
    let (toggle, toggle_label) = if playing {
        (Control::Pause, Text::GroupPause)
    } else {
        (Control::Resume, Text::GroupResume)
    };
    let chapters = offers_chapters(&group);
    let id = group.id.clone();
    let control = move |action: Control| {
        let id = id.clone();
        move |_: MouseEvent| {
            let id = id.clone();
            act(app, busy, async move |app: &mut App| match action {
                Control::Pause => app.pause_group(&id).await,
                Control::Resume => app.resume_group(&id).await,
                Control::Skip(skip) => app.skip_group(&id, skip).await,
                Control::Volume(volume) => app.set_group_volume(&id, volume).await,
            });
        }
    };
    rsx! {
        if group.handoff.is_some() {
            div { class: "actions", role: "group",
                button {
                    r#type: "button",
                    disabled: busy(),
                    onclick: control(toggle),
                    {text(toggle_label)}
                }
                button {
                    r#type: "button",
                    class: "secondary",
                    disabled: busy(),
                    onclick: control(Control::Skip(Skip::Back15)),
                    {text(Text::GroupBack15)}
                }
                button {
                    r#type: "button",
                    class: "secondary",
                    disabled: busy(),
                    onclick: control(Control::Skip(Skip::Forward30)),
                    {text(Text::GroupForward30)}
                }
                if chapters {
                    button {
                        r#type: "button",
                        class: "secondary",
                        disabled: busy(),
                        onclick: control(Control::Skip(Skip::PreviousChapter)),
                        {text(Text::GroupPreviousChapter)}
                    }
                    button {
                        r#type: "button",
                        class: "secondary",
                        disabled: busy(),
                        onclick: control(Control::Skip(Skip::NextChapter)),
                        {text(Text::GroupNextChapter)}
                    }
                }
            }
        }
        if let Some(volume) = group.volume {
            div { class: "volume", role: "group",
                button {
                    r#type: "button",
                    class: "secondary",
                    aria_label: text(Text::GroupVolumeDown),
                    disabled: busy() || volume == 0,
                    onclick: control(Control::Volume(volume_step(volume, false))),
                    "−"
                }
                span { class: "detail", {i18n::group_volume(language, volume)} }
                button {
                    r#type: "button",
                    class: "secondary",
                    aria_label: text(Text::GroupVolumeUp),
                    disabled: busy() || volume >= MAX_VOLUME,
                    onclick: control(Control::Volume(volume_step(volume, true))),
                    "+"
                }
            }
        }
    }
}

/// What a button on a Group's row does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Control {
    Pause,
    Resume,
    Skip(Skip),
    Volume(u8),
}

/// A Group's members as its row lists them: "Kitchen, Bath".
fn member_names(group: &Group) -> String {
    let names: Vec<&str> = group
        .members
        .iter()
        .map(|member| member.name.as_str())
        .collect();
    names.join(", ")
}

#[component]
fn SettingsScreen(app: Signal<App>, busy: Signal<bool>, notice: Option<Notice>) -> Element {
    let text = |text| app.read().text(text);
    let (library_server, username, bridge_url, choice) = {
        let app = app.read();
        let Some(session) = app.session() else {
            return rsx! {};
        };
        (
            session.library_server.clone(),
            session.user.username.clone(),
            app.bridge_url().unwrap_or_default().to_owned(),
            app.language_choice(),
        )
    };
    rsx! {
        nav {
            NavButton {
                busy,
                label: text(Text::HomeTitle),
                onclick: move |_| act(app, busy, async |app: &mut App| app.open_home().await),
            }
        }
        h1 { {text(Text::SettingsTitle)} }
        NoticeView { app, notice }
        dl {
            dt { {text(Text::SettingsLibraryServer)} }
            dd {
                if let Some(name) = &library_server.name {
                    span { class: "name", "{name}" }
                }
                span { class: "url", "{library_server.base_url}" }
            }
            dt { {text(Text::SettingsAccount)} }
            dd { "{username}" }
            dt { {text(Text::Bridge)} }
            dd { "{bridge_url}" }
        }
        SwitchList { app, busy }
        button {
            r#type: "button",
            class: "secondary",
            disabled: busy(),
            onclick: move |_| act(app, busy, async |app: &mut App| app.open_login().await),
            {text(Text::SettingsLogInElsewhere)}
        }
        label {
            {text(Text::SettingsLanguage)}
            select {
                // One action at a time: a second `act` would work on a stale copy of the App.
                disabled: busy(),
                onchange: move |event| {
                    let picked = LanguageChoice::ALL
                        .into_iter()
                        .find(|choice| choice_value(*choice) == event.value());
                    if let Some(picked) = picked {
                        act(app, busy, async move |app: &mut App| app.set_language(picked).await);
                    }
                },
                for option_choice in LanguageChoice::ALL {
                    option {
                        key: "{choice_value(option_choice)}",
                        value: choice_value(option_choice),
                        selected: option_choice == choice,
                        {text(option_choice.text())}
                    }
                }
            }
        }
        button {
            r#type: "button",
            disabled: busy(),
            onclick: move |_| act(app, busy, async |app: &mut App| app.log_out().await),
            {text(if busy() { Text::Busy } else { Text::SettingsLogout })}
        }
    }
}

/// The `<option>` value for a language choice.
fn choice_value(choice: LanguageChoice) -> &'static str {
    match choice {
        LanguageChoice::System => "system",
        LanguageChoice::English => "en",
        LanguageChoice::German => "de",
    }
}

/// A signal that changes every second while its component lives, for components showing
/// Local playback, which moves on without the App's actions.
fn use_second_ticks() -> Signal<u64> {
    let mut ticks = use_signal(|| 0);
    use_future(move || async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            ticks += 1;
        }
    });
    ticks
}

/// Above every logged-in screen but Now playing, while something plays on this phone: what
/// plays, opening Now playing.
#[component]
fn NowPlayingBar(app: Signal<App>, busy: Signal<bool>) -> Element {
    let ticks = use_second_ticks();
    ticks.read();
    let Some(status) = app.read().local_status() else {
        return rsx! {};
    };
    let label = app.read().text(Text::NowPlayingTitle);
    rsx! {
        nav { class: "now-playing-bar",
            button {
                r#type: "button",
                class: "secondary",
                disabled: busy(),
                onclick: move |_| app.write().open_now_playing(),
                "{label}: {status.title}"
            }
        }
    }
}

/// What plays on this phone, with its controls: play or pause, 15 s back, 30 s forward, stop
/// and the Playback speed. All are off while any action runs.
#[component]
fn NowPlayingScreen(app: Signal<App>, busy: Signal<bool>) -> Element {
    let ticks = use_second_ticks();
    ticks.read();
    let text = |text| app.read().text(text);
    let status = app.read().local_status();
    let language = app.read().language();
    let control = move |action: LocalControl| {
        move |_: MouseEvent| {
            act(app, busy, async move |app: &mut App| match action {
                LocalControl::Toggle => app.toggle_local().await,
                LocalControl::Skip(skip) => app.skip_local(skip).await,
                LocalControl::Speed(speed) => app.set_local_speed(speed).await,
                LocalControl::Stop => app.stop_local().await,
            });
        }
    };
    let notice = app.read().now_playing_notice();
    rsx! {
        BackButton { app, busy }
        h1 { {text(Text::NowPlayingTitle)} }
        NoticeView { app, notice }
        if let Some(status) = status {
            if let Some(artwork) = &status.artwork_url {
                img { class: "artwork", src: "{artwork}", alt: "" }
            }
            p { class: "title", "{status.title}" }
            if let Some(artist) = &status.artist {
                p { class: "byline", "{artist}" }
            }
            p { class: "detail", {i18n::position(status.position, status.duration)} }
            div { class: "actions", role: "group",
                button {
                    r#type: "button",
                    disabled: busy(),
                    onclick: control(LocalControl::Toggle),
                    {text(if status.playing { Text::GroupPause } else { Text::LocalPlay })}
                }
                button {
                    r#type: "button",
                    class: "secondary",
                    disabled: busy(),
                    onclick: control(LocalControl::Skip(LocalSkip::Back15)),
                    {text(Text::GroupBack15)}
                }
                button {
                    r#type: "button",
                    class: "secondary",
                    disabled: busy(),
                    onclick: control(LocalControl::Skip(LocalSkip::Forward30)),
                    {text(Text::GroupForward30)}
                }
                button {
                    r#type: "button",
                    class: "secondary",
                    disabled: busy(),
                    onclick: control(LocalControl::Stop),
                    {text(Text::LocalStop)}
                }
            }
            p { class: "detail", {text(Text::LocalSpeed)} }
            div { class: "filters", role: "group", aria_label: text(Text::LocalSpeed),
                for option in Speed::ALL {
                    button {
                        key: "{option:?}",
                        r#type: "button",
                        class: if option == status.speed { "selected" } else { "" },
                        aria_pressed: option == status.speed,
                        disabled: busy(),
                        onclick: control(LocalControl::Speed(option)),
                        {i18n::speed(language, option)}
                    }
                }
            }
        } else {
            p { {text(Text::NowPlayingNone)} }
        }
    }
}

/// What a button on Now playing does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum LocalControl {
    Toggle,
    Skip(LocalSkip),
    Speed(Speed),
    Stop,
}

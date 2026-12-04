//! The environments side by side (#23, screen 44): which one the window
//! shows, whether the others answer, and switching between them.
//!
//! Every window belongs to one daemon for its whole life: switching opens a
//! new window and closes the old one, so a page can never navigate across.
//! An environment that doesn't answer gets the app's own page saying so; the
//! app never opens another one in its place.
//!
//! The daemon's page may ask two things: the list (names, reachability and
//! round trip, never a URL) and to switch to a name on it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use serde::Serialize;
use tauri::http::{Request, Response, StatusCode, header};
use tauri::ipc::CapabilityBuilder;
use tauri::webview::{NewWindowResponse, PageLoadEvent, PermissionKind, PermissionResponse};
use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::protocol_version::PROTOCOL_VERSION;
use crate::target::{self, BrowserLimit, Catalog, Target};
use crate::{health, local, notify, tray, update};

/// The scheme of the app's own pages.
pub const SCHEME: &str = "perch-shell";
const PAGE: &str = "perch-shell://localhost/";
/// Every window's label starts with this.
const WINDOW: &str = "env-";
/// A page may switch at most this often, so two daemons can't bounce the
/// window between each other.
const PAGE_SWITCH_GAP: Duration = Duration::from_secs(2);
/// A report older than this is measured again when the list is asked for.
const FRESH: Duration = Duration::from_secs(10);

#[derive(Debug, Default, Clone)]
struct Health {
    /// `None` until measured.
    online: Option<bool>,
    ms: Option<u32>,
    /// Unix seconds of the first failed try since it last answered.
    since: Option<u64>,
    error: String,
    checked: Option<Instant>,
    checking: bool,
}

impl Health {
    fn record(&mut self, result: &Result<health::Probe, String>, now: Instant, unix: u64) {
        self.checked = Some(now);
        self.checking = false;
        match result {
            Ok(probe) => {
                self.online = Some(true);
                self.ms = Some(probe.ms);
                self.since = None;
                self.error.clear();
            }
            Err(e) => {
                self.online = Some(false);
                self.ms = None;
                self.since.get_or_insert(unix);
                self.error.clone_from(e);
            }
        }
    }

    fn stale(&self, now: Instant) -> bool {
        !self.checking
            && self
                .checked
                .is_none_or(|at| now.duration_since(at) >= FRESH)
    }
}

/// The app's own page.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Page {
    Connecting(usize),
    Unreachable(usize, String),
    Incompatible(usize, u32),
    Choose(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Content {
    Daemon(usize),
    Page(Page),
}

impl Content {
    fn after_probe(at: usize, result: Result<health::Probe, String>) -> Self {
        match result {
            Ok(health::Probe {
                protocol: Some(version),
                ..
            }) if version != PROTOCOL_VERSION => Self::Page(Page::Incompatible(at, version)),
            Ok(_) => Self::Daemon(at),
            Err(error) => Self::Page(Page::Unreachable(at, error)),
        }
    }
}

#[derive(Debug, Default)]
struct State {
    health: BTreeMap<usize, Health>,
    /// The window on screen.
    window: Option<(String, Content)>,
    /// Counts switches; only the newest one may open a window.
    wanted: u64,
    windows: u64,
    page_switched: Option<Instant>,
    /// The user's own switch is still on its way.
    user_pending: bool,
    /// The daemon on this computer answered: offered while there are no
    /// environments (#100).
    local: Option<Url>,
    /// Pairing with it or adding an environment is on its way.
    adding: bool,
}

/// Who asked for a switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    /// A click in the tray, on the app's own page or on a notification.
    User,
    /// A daemon's page.
    Page,
}

impl State {
    /// Count a new switch and return its number, unless a page asks while the
    /// user's own is still on its way.
    fn request(&mut self, by: By) -> Option<u64> {
        if by == By::Page && self.user_pending {
            return None;
        }
        self.user_pending = by == By::User;
        self.wanted += 1;
        Some(self.wanted)
    }
}

pub struct Shell {
    targets: Vec<Target>,
    /// Where environments.toml and config.toml are.
    config_dir: PathBuf,
    /// Pairing codes are used once: a window opened again starts without.
    used: Mutex<Vec<bool>>,
    state: Mutex<State>,
    offer: Mutex<Offer>,
}

/// What this run of the app can do for a daemon's page.
#[derive(Debug, Default, Clone, Copy)]
pub struct Offer {
    /// There is a tray.
    pub tray: bool,
    /// The pages may draw it and notify.
    pub granted: bool,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl Shell {
    pub fn new(targets: Vec<Target>, config_dir: PathBuf) -> Self {
        Self {
            used: Mutex::new(vec![false; targets.len()]),
            targets,
            config_dir,
            state: Mutex::default(),
            offer: Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn find(&self, name: &str) -> Option<usize> {
        self.targets.iter().position(|t| t.name == name)
    }

    /// The environment on screen, or being opened.
    fn current(&self, state: &State) -> Option<usize> {
        match &state.window.as_ref()?.1 {
            Content::Daemon(at) => Some(*at),
            Content::Page(
                Page::Connecting(at) | Page::Unreachable(at, _) | Page::Incompatible(at, _),
            ) => Some(*at),
            Content::Page(Page::Choose(_)) => None,
        }
    }

    fn view(&self, now: Instant) -> View {
        let state = self.state();
        let current = self.current(&state);
        let list = self
            .targets
            .iter()
            .enumerate()
            .map(|(at, t)| {
                let health = state.health.get(&at).cloned().unwrap_or_default();
                Entry {
                    name: t.name.clone(),
                    default: t.default,
                    current: current == Some(at),
                    switchable: t.url.is_ok(),
                    state: match health.online {
                        _ if t.url.is_err() => "invalid",
                        Some(true) => "online",
                        Some(false) => "offline",
                        None => "unknown",
                    },
                    ms: health.ms,
                    since: health.since,
                    checking: health.checking || health.stale(now),
                }
            })
            .collect();
        View { list }
    }

    /// The names for the tray, and which one is shown.
    pub fn menu_entries(&self) -> Vec<(String, bool)> {
        let state = self.state();
        let current = self.current(&state);
        self.targets
            .iter()
            .enumerate()
            .filter(|(_, t)| t.url.is_ok())
            .map(|(at, t)| (t.name.clone(), current == Some(at)))
            .collect()
    }
}

#[derive(Debug, Serialize)]
pub struct Entry {
    name: String,
    default: bool,
    current: bool,
    switchable: bool,
    state: &'static str,
    ms: Option<u32>,
    since: Option<u64>,
    /// A fresh measurement is on its way.
    checking: bool,
}

#[derive(Debug, Serialize)]
pub struct View {
    list: Vec<Entry>,
}

/// The window on screen.
pub fn window(app: &AppHandle) -> Option<WebviewWindow> {
    let label = app
        .try_state::<Shell>()?
        .state()
        .window
        .as_ref()
        .map(|w| w.0.clone())?;
    app.get_webview_window(&label)
}

/// Whether `label` is the window on screen, shows a daemon and is still on that
/// daemon's origin: only that one is listened to.
pub fn is_daemon_window(app: &AppHandle, label: &str) -> bool {
    let Some(shell) = app.try_state::<Shell>() else {
        return false;
    };
    let daemon = match &shell.state().window {
        Some((l, Content::Daemon(at))) if l == label => shell.targets[*at].url.clone().ok(),
        _ => None,
    };
    daemon.is_some_and(|daemon| {
        app.get_webview_window(label)
            .and_then(|window| window.url().ok())
            .is_some_and(|url| target::same_origin(&daemon, &url))
    })
}

/// Open the app: the start environment, or the page asking for a choice.
pub fn start(
    app: &AppHandle,
    catalog_start: Result<usize, String>,
    offer: Offer,
    pair_on_launch: bool,
) -> Result<()> {
    let shell = app.state::<Shell>();
    *shell.offer.lock().unwrap_or_else(|e| e.into_inner()) = offer;
    match catalog_start {
        Ok(at) => {
            open(app, Content::Page(Page::Connecting(at)), By::User, false)?;
            connect(app, at, By::User, pair_on_launch)?;
        }
        Err(why) => {
            open(app, Content::Page(Page::Choose(why)), By::User, false)?;
            look_for_local(app);
        }
    }
    Ok(())
}

/// With no environments at all, ask whether a daemon answers on this
/// computer; the page then offers it. Only a perch daemon (it names its
/// protocol) counts.
fn look_for_local(app: &AppHandle) {
    let shell = app.state::<Shell>();
    if !local::offers_local(&shell.targets) {
        return;
    }
    let Some(url) = local::local_url(&shell.config_dir) else {
        return;
    };
    let app = app.clone();
    thread::spawn(move || {
        let Ok(health::Probe {
            protocol: Some(_), ..
        }) = health::probe(&url)
        else {
            return;
        };
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            let shell = handle.state::<Shell>();
            shell.state().local = Some(url);
            if let Some(window) = window(&handle)
                && matches!(
                    &shell.state().window,
                    Some((_, Content::Page(Page::Choose(_))))
                )
                && let Err(e) = window.reload()
            {
                eprintln!("perch-desktop: can't show the local daemon: {e}");
            }
        });
    });
}

/// Whether the app's own page asking for a choice is on screen and nothing is
/// being added yet; marks the start of an addition.
fn begin_adding(app: &AppHandle, label: &str) -> bool {
    let shell = app.state::<Shell>();
    let mut state = shell.state();
    let choosing = matches!(
        &state.window,
        Some((shown, Content::Page(Page::Choose(_)))) if shown == label
    );
    if !choosing || state.adding {
        return false;
    }
    state.adding = true;
    true
}

/// The new environment is in the file: start the app again on it.
fn restart(app: &AppHandle, code: Option<&str>) -> Result<()> {
    local::relaunch(code)?;
    app.exit(0);
    Ok(())
}

/// Something went wrong while adding: say so on the page.
fn failed(app: &AppHandle, why: &anyhow::Error) {
    app.state::<Shell>().state().adding = false;
    let page = Page::Choose(format!("That didn't work: {why:#}"));
    if let Err(e) = open(app, Content::Page(page), By::User, false) {
        eprintln!("perch-desktop: {e:#}");
    }
}

/// "Use perch on this computer": a fresh code from the local daemon, the
/// environment in the file as `default`, and the app again, pairing itself.
fn use_local(app: &AppHandle, label: &str) {
    let shell = app.state::<Shell>();
    if shell.state().local.is_none() {
        return;
    }
    if !local::offers_local(&shell.targets) || !begin_adding(app, label) {
        return;
    }
    let config_dir = shell.config_dir.clone();
    let app = app.clone();
    thread::spawn(move || {
        // The probe only decided to offer it: the code goes to the listener
        // of the daemon that issued it, which may not be the probed port.
        let result = local::issue_code(&local::perch_binary()).and_then(|code| {
            local::add_environment(&config_dir, local::LOCAL_ENV, code.url.as_str())?;
            Ok(code.code)
        });
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || {
            if let Err(e) = result.and_then(|code| restart(&handle, Some(&code))) {
                failed(&handle, &e);
            }
        });
    });
}

/// The form on the page: add a remote environment by name and URL.
fn add_remote(app: &AppHandle, label: &str, name: &str, url: &str) {
    if !begin_adding(app, label) {
        return;
    }
    let config_dir = app.state::<Shell>().config_dir.clone();
    let result = local::add_environment(&config_dir, name.trim(), url.trim())
        .and_then(|()| restart(app, None));
    if let Err(e) = result {
        failed(app, &e);
    }
}

/// Switch to the environment `name`, if it is one.
pub fn switch(app: &AppHandle, name: &str, by: By) -> Result<()> {
    let shell = app.state::<Shell>();
    let at = shell
        .find(name)
        .ok_or_else(|| anyhow!("no such environment"))?;
    if let Err(e) = &shell.targets[at].url {
        return Err(anyhow!("this environment can't be opened: {e}"));
    }
    let shown = matches!(&shell.state().window, Some((_, Content::Daemon(n))) if *n == at);
    if !shown {
        return connect(app, at, by, false);
    }
    // The user picking what is on screen calls off a switch on its way.
    if by == By::User {
        let mut state = shell.state();
        state.request(by);
        state.user_pending = false;
    }
    Ok(())
}

/// Ask the daemon off the main thread, then show it or say why not.
fn connect(app: &AppHandle, at: usize, by: By, pair_on_launch: bool) -> Result<()> {
    let shell = app.state::<Shell>();
    let url = shell.targets[at].url.clone().map_err(|e| anyhow!(e))?;
    let wanted = {
        let mut state = shell.state();
        let wanted = state
            .request(by)
            .ok_or_else(|| anyhow!("another switch is on its way"))?;
        state.health.entry(at).or_default().checking = true;
        wanted
    };
    let app = app.clone();
    thread::spawn(move || {
        let result = health::probe(&url);
        let handle = app.clone();
        let done = app.run_on_main_thread(move || {
            let shell = handle.state::<Shell>();
            {
                let mut state = shell.state();
                state
                    .health
                    .entry(at)
                    .or_default()
                    .record(&result, Instant::now(), unix_now());
                if state.wanted != wanted {
                    return;
                }
                state.user_pending = false;
            }
            let content = Content::after_probe(at, result);
            if let Err(e) = open(&handle, content, by, pair_on_launch) {
                eprintln!("perch-desktop: can't open a window: {e:#}");
            }
        });
        if let Err(e) = done {
            eprintln!("perch-desktop: can't reach the window thread: {e}");
        }
    });
    Ok(())
}

/// Measure the environments whose report is old.
fn refresh(app: &AppHandle) {
    let shell = app.state::<Shell>();
    let now = Instant::now();
    let due: Vec<(usize, Url)> = {
        let mut state = shell.state();
        shell
            .targets
            .iter()
            .enumerate()
            .filter_map(|(at, t)| {
                let url = t.url.as_ref().ok()?;
                let health = state.health.entry(at).or_default();
                health.stale(now).then(|| {
                    health.checking = true;
                    (at, url.clone())
                })
            })
            .collect()
    };
    for (at, url) in due {
        let app = app.clone();
        thread::spawn(move || {
            let result = health::probe(&url);
            app.state::<Shell>()
                .state()
                .health
                .entry(at)
                .or_default()
                .record(&result, Instant::now(), unix_now());
        });
    }
}

/// FNV-1a: the store names have to stay the same from one build to the next,
/// which the standard hasher doesn't promise.
fn fnv(seed: u64, text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325 ^ seed, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Where a daemon keeps its cookies. Browsers hand a host's cookies to every
/// port of it, so every origin gets a store of its own: a readable start and a
/// hash of the whole origin.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn store_name(url: &Url) -> String {
    let origin = origin(url);
    let readable: String = origin
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(40)
        .collect();
    format!("{readable}-{:016x}", fnv(0, &origin))
}

/// The same for macOS, which takes an identifier instead of a folder.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn store_id(url: &Url) -> [u8; 16] {
    let origin = origin(url);
    let mut id = [0; 16];
    id[..8].copy_from_slice(&fnv(0, &origin).to_be_bytes());
    id[8..].copy_from_slice(&fnv(1, &origin).to_be_bytes());
    id
}

/// Put `content` in a new window and close the one before.
fn open(app: &AppHandle, content: Content, by: By, pair_on_launch: bool) -> Result<()> {
    let shell = app.state::<Shell>();
    let offer = *shell.offer.lock().unwrap_or_else(|e| e.into_inner());
    let (label, before) = {
        let mut state = shell.state();
        state.windows += 1;
        let label = format!("{WINDOW}{}", state.windows);
        // Set before the window exists: its first request is already served
        // by this.
        let before = state.window.replace((label.clone(), content.clone()));
        (label, before)
    };
    let old = before.as_ref().and_then(|(l, _)| app.get_webview_window(l));
    // A daemon moving the window must not pull it over what the user is doing.
    let focus = by == By::User
        || old
            .as_ref()
            .is_some_and(|w| w.is_focused().unwrap_or(false));
    let built = build(app, &shell, &label, &content, offer, focus, pair_on_launch);
    let window = match built {
        Ok(window) => window,
        Err(e) => {
            shell.state().window = before;
            return Err(e);
        }
    };
    if let Some(old) = old {
        if old.is_maximized().unwrap_or(false) {
            let _ = window.maximize();
        } else {
            // The page's size: GTK counts its own title bar and shadow in
            // the window's inner size, which would grow with every switch.
            if let Ok(size) = old.as_ref().size() {
                let _ = window.set_size(size);
            }
            // On Linux the window manager places it: GTK's own shadow is
            // part of the position it reports, and the window would creep.
            if !cfg!(target_os = "linux")
                && let Ok(position) = old.outer_position()
            {
                let _ = window.set_position(position);
            }
        }
        let _ = old.destroy();
    }
    if focus {
        let _ = window.set_focus();
    }
    if offer.tray {
        // The count and the list belonged to the page before.
        tray::reset(app);
    }
    Ok(())
}

fn build(
    app: &AppHandle,
    shell: &Shell,
    label: &str,
    content: &Content,
    offer: Offer,
    focus: bool,
    pair_on_launch: bool,
) -> Result<WebviewWindow> {
    let builder = match content {
        Content::Daemon(at) => {
            let target = &shell.targets[*at];
            let mut url = target.url.clone().map_err(|e| anyhow!(e))?;
            let daemon = url.clone();
            if shell.used.lock().unwrap_or_else(|e| e.into_inner())[*at] {
                url.set_fragment(None);
            }
            let loaded = *at;
            let popup_daemon = daemon.clone();
            let daemon_url = daemon.clone();
            let limit = BrowserLimit::new(Duration::from_secs(1));
            let script = marker(offer, pair_on_launch.then_some(&url));
            let mut builder = WebviewWindowBuilder::new(app, label, WebviewUrl::External(url))
                .title(format!("perch - {}", target.name))
                .initialization_script(script)
                // Only a page that loaded has had the pairing code.
                .on_page_load(move |window, payload| {
                    if payload.event() == PageLoadEvent::Finished
                        && let Some(shell) = window.try_state::<Shell>()
                    {
                        shell.used.lock().unwrap_or_else(|e| e.into_inner())[loaded] = true;
                    }
                })
                .on_navigation(move |url| target::may_navigate(&daemon, url))
                // `target=_blank` and `window.open` never get a Tauri window.
                .on_new_window(move |url, _| {
                    if limit.opens(&popup_daemon, &url, Instant::now()) {
                        open_external(&url);
                    }
                    NewWindowResponse::Deny
                })
                .on_permission_request(|_, kind| permission(kind));
            #[cfg(target_os = "macos")]
            {
                builder = builder.profile_identifier(store_id(&daemon_url));
            }
            #[cfg(not(target_os = "macos"))]
            {
                let origins = app.path().app_local_data_dir()?.join("origins");
                builder = builder.data_directory(origins.join(store_name(&daemon_url)));
            }
            builder
        }
        Content::Page(_) => {
            let handle = app.clone();
            let page_label = label.to_owned();
            WebviewWindowBuilder::new(app, label, WebviewUrl::CustomProtocol(PAGE.parse()?))
                .title("perch")
                .on_navigation(move |url| match page_link(url) {
                    Some(Link::Page) => true,
                    Some(Link::Local) => {
                        let app = handle.clone();
                        let label = page_label.clone();
                        let _ = handle.run_on_main_thread(move || use_local(&app, &label));
                        false
                    }
                    Some(Link::Add { name, url }) => {
                        let app = handle.clone();
                        let label = page_label.clone();
                        let _ = handle
                            .run_on_main_thread(move || add_remote(&app, &label, &name, &url));
                        false
                    }
                    Some(Link::Go(name)) => {
                        // The app's own page, so a click of the user.
                        let app = handle.clone();
                        let later = handle.run_on_main_thread(move || retry(&app, &name));
                        if let Err(e) = later {
                            eprintln!("perch-desktop: can't switch: {e}");
                        }
                        false
                    }
                    Some(Link::Update) => {
                        let app = handle.clone();
                        let label = page_label.clone();
                        let _ = handle.run_on_main_thread(move || {
                            let shown = matches!(
                                &app.state::<Shell>().state().window,
                                Some((shown, Content::Page(Page::Incompatible(_, version))))
                                    if shown == &label && *version > PROTOCOL_VERSION
                            );
                            if shown {
                                update::check(&app, true);
                            }
                        });
                        false
                    }
                    None => false,
                })
                .on_new_window(|_, _| NewWindowResponse::Deny)
                .on_permission_request(|_, _| PermissionResponse::Deny)
        }
    };
    let window = builder
        .focused(focus)
        .inner_size(1280.0, 800.0)
        .min_inner_size(360.0, 480.0)
        // Let the page handle perch shortcuts before WebView2's own actions.
        .browser_accelerator_keys(false)
        .on_download(|_, _| false)
        .build()?;
    if matches!(content, Content::Daemon(_)) {
        enable_microphone(&window)?;
    }
    Ok(window)
}

/// A link of the app's own page was followed.
fn retry(app: &AppHandle, name: &str) {
    if let Err(e) = switch(app, name, By::User) {
        eprintln!("perch-desktop: {e:#}");
    }
}

/// What the page is told before its own scripts run.
fn marker(offer: Offer, pairing_url: Option<&Url>) -> String {
    // The grant belongs to the explicit launch document, even if a redirect
    // or a subframe loads before the daemon page.
    let pair_on_launch = pairing_url.map_or_else(
        || "false".to_owned(),
        |url| {
            let url = serde_json::to_string(url.as_str()).expect("serializing a URL string");
            format!("window === window.top && window.location.href === {url}")
        },
    );
    format!(
        "Object.defineProperty(window, '__PERCH_DESKTOP__', \
         {{ value: Object.freeze({{ tray: {}, notify: {}, environments: true, pairOnLaunch: {pair_on_launch} }}) }});",
        offer.tray && offer.granted,
        notify::SUPPORTED && offer.granted
    )
}

/// The environment on screen, when there is more than one to tell apart.
pub fn name_among_several(app: &AppHandle) -> Option<String> {
    let shell = app.try_state::<Shell>()?;
    if shell.targets.len() < 2 {
        return None;
    }
    match &shell.state().window {
        Some((_, Content::Daemon(at))) => Some(shell.targets[*at].name.clone()),
        _ => None,
    }
}

fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// A notification of the daemon at `from` was clicked: tell its page when it is
/// on screen, otherwise open that environment. Must run on the main thread.
pub fn notice_clicked(app: &AppHandle, from: &str, script: &str) {
    let Some(shell) = app.try_state::<Shell>() else {
        return;
    };
    let is_from = |at: usize| matches!(&shell.targets[at].url, Ok(url) if origin(url) == from);
    let shown = match &shell.state().window {
        Some((_, Content::Daemon(at))) => Some(*at),
        _ => None,
    };
    if shown.is_some_and(is_from) {
        if let Some(window) = window(app)
            && window.url().is_ok_and(|url| origin(&url) == from)
            && let Err(e) = window.eval(script)
        {
            eprintln!("perch-desktop: can't pass a notification click to the page: {e}");
        }
    } else if let Some(at) = (0..shell.targets.len()).find(|at| is_from(*at))
        && let Err(e) = switch(app, &shell.targets[at].name, By::User)
    {
        eprintln!("perch-desktop: {e:#}");
    }
}

/// What the page may use. The microphone, for dictation: only the daemon's own
/// origin ever runs in its window (`on_navigation`, and its CSP allows no
/// frames). Camera, screen capture, location, notifications and the rest: no.
fn permission(kind: PermissionKind) -> PermissionResponse {
    match kind {
        PermissionKind::Microphone => PermissionResponse::Allow,
        _ => PermissionResponse::Deny,
    }
}

/// WebKitGTK ships with `getUserMedia` switched off.
#[cfg(target_os = "linux")]
fn enable_microphone(window: &WebviewWindow) -> tauri::Result<()> {
    use webkit2gtk::{SettingsExt, WebViewExt};
    window.with_webview(|webview| {
        if let Some(settings) = WebViewExt::settings(&webview.inner()) {
            settings.set_enable_media_stream(true);
        }
    })
}

#[cfg(not(target_os = "linux"))]
fn enable_microphone(_: &WebviewWindow) -> tauri::Result<()> {
    Ok(())
}

/// Hand an http(s) link to the system browser.
fn open_external(url: &Url) {
    if !matches!(url.scheme(), "http" | "https") {
        return;
    }
    if let Err(e) = open::that_detached(url.as_str()) {
        eprintln!("perch-desktop: can't open {url} in the browser: {e}");
    }
}

/// Let the daemons' pages ask for the list and for a switch.
pub fn grant(app: &AppHandle, targets: &[Target]) -> Result<()> {
    let mut capability = CapabilityBuilder::new("environments")
        .local(false)
        .window(format!("{WINDOW}*"))
        .permission("allow-environments")
        .permission("allow-switch-environment");
    let mut any = false;
    for url in targets.iter().filter_map(|t| t.url.as_ref().ok()) {
        if let Some(pattern) = tray::origin_pattern(url) {
            capability = capability.remote(pattern);
            any = true;
        }
    }
    if any {
        app.add_capability(capability)?;
    }
    Ok(())
}

#[tauri::command]
pub fn environments(app: AppHandle, window: tauri::Window) -> Result<View, String> {
    if !is_daemon_window(&app, window.label()) {
        return Err("not the window on screen".to_string());
    }
    refresh(&app);
    Ok(app.state::<Shell>().view(Instant::now()))
}

#[tauri::command]
pub fn switch_environment(
    app: AppHandle,
    window: tauri::Window,
    name: String,
) -> Result<(), String> {
    if !is_daemon_window(&app, window.label()) {
        return Err("not the window on screen".to_string());
    }
    {
        let shell = app.state::<Shell>();
        let mut state = shell.state();
        if !page_may_switch(&mut state.page_switched, Instant::now()) {
            return Err("switching too fast".to_string());
        }
    }
    switch(&app, &name, By::Page).map_err(|e| format!("{e:#}"))
}

fn page_may_switch(last: &mut Option<Instant>, now: Instant) -> bool {
    let may = last.is_none_or(|at| now.duration_since(at) >= PAGE_SWITCH_GAP);
    if may {
        *last = Some(now);
    }
    may
}

/// What a navigation inside the app's own page means.
#[derive(Debug, PartialEq, Eq)]
enum Link {
    Page,
    Go(String),
    Update,
    /// Use the daemon on this computer.
    Local,
    /// The form: a remote environment to add.
    Add {
        name: String,
        url: String,
    },
}

fn page_link(url: &Url) -> Option<Link> {
    // Windows serves custom schemes as http://<scheme>.localhost.
    let ours = (url.scheme() == SCHEME && url.host_str() == Some("localhost"))
        || (url.scheme() == "http" && url.host_str() == Some("perch-shell.localhost"));
    if !ours || url.fragment().is_some() {
        return None;
    }
    if url.path() == "/add" {
        // The form's GET: exactly a name and a URL, each once.
        let mut name = None;
        let mut address = None;
        for (key, value) in url.query_pairs() {
            let slot = match key.as_ref() {
                "name" => &mut name,
                "url" => &mut address,
                _ => return None,
            };
            if slot.replace(value.into_owned()).is_some() {
                return None;
            }
        }
        return Some(Link::Add {
            name: name?,
            url: address?,
        });
    }
    if url.query().is_some() {
        return None;
    }
    match url.path() {
        "" | "/" => Some(Link::Page),
        "/update" => Some(Link::Update),
        "/local" => Some(Link::Local),
        path => {
            // Encoded by `link`: a name may hold spaces and brackets (`--url`).
            let hex = path.strip_prefix("/go/")?;
            let bytes = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
                .collect::<Option<Vec<u8>>>()?;
            String::from_utf8(bytes).ok().map(Link::Go)
        }
    }
}

fn link(name: &str) -> String {
    let hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
    format!("/go/{hex}")
}

fn escape(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '&' => "&amp;".to_string(),
            '<' => "&lt;".to_string(),
            '>' => "&gt;".to_string(),
            '"' => "&quot;".to_string(),
            '\'' => "&#39;".to_string(),
            c => c.to_string(),
        })
        .collect()
}

const STYLE: &str = "\
:root{color-scheme:dark light;--bg:#171513;--card:#211e1b;--line:#35302a;--text:#efe9df;--dim:#a89e90;--need:#e0b056}
@media (prefers-color-scheme:light){:root{--bg:#f6f2ea;--card:#fffdf9;--line:#ddd5c8;--text:#1f1b16;--dim:#6b6256}}
body{margin:0;min-height:100vh;display:grid;place-items:center;background:var(--bg);color:var(--text);font:14px/1.5 system-ui,sans-serif}
main{width:min(30rem,calc(100% - 2rem));padding:1.5rem 0}
h1{font-size:1.25rem;margin:0 0 .5rem}
p{margin:.25rem 0;color:var(--dim);overflow-wrap:anywhere}
ul{list-style:none;padding:0;margin:1.25rem 0 0}
li{margin:.375rem 0}
a,.off{display:flex;justify-content:space-between;gap:1rem;padding:.625rem .875rem;border-radius:.625rem;border:1px solid var(--line);background:var(--card);color:var(--text);text-decoration:none}
a:hover,a:focus-visible{border-color:var(--need)}
.off{opacity:.6}
span{color:var(--dim);overflow-wrap:anywhere}
form{margin:1.5rem 0 0;display:grid;gap:.5rem}
h2{font-size:.875rem;margin:0;color:var(--dim);font-weight:600}
label{display:grid;gap:.25rem;color:var(--dim)}
input{font:inherit;padding:.5rem .75rem;border-radius:.5rem;border:1px solid var(--line);background:var(--card);color:var(--text)}
input:focus-visible{outline:none;border-color:var(--need)}
button{justify-self:start;font:inherit;font-weight:600;padding:.5rem 1rem;border-radius:.5rem;border:0;background:var(--text);color:var(--bg);cursor:pointer}";

/// The app's own page: no script, only links the window turns into switches.
fn render(targets: &[Target], page: &Page, updates: bool, local: Option<&Url>) -> String {
    let named = |at: usize| escape(&targets[at].name);
    let address = |at: usize| match &targets[at].url {
        Ok(url) => {
            let mut url = url.clone();
            url.set_fragment(None);
            escape(url.as_str())
        }
        Err(e) => escape(e),
    };
    let (title, text, retry) = match page {
        Page::Connecting(at) => (
            format!("Connecting to {}…", named(*at)),
            vec![address(*at)],
            None,
        ),
        Page::Unreachable(at, why) => (
            format!("Can't reach {}", named(*at)),
            vec![
                address(*at),
                escape(why),
                "Nothing else was opened in its place.".to_string(),
            ],
            Some(*at),
        ),
        Page::Incompatible(at, version) => (
            if *version > PROTOCOL_VERSION {
                "Update perch desktop".to_string()
            } else {
                "Update the perch daemon".to_string()
            },
            vec![
                format!(
                    "{} uses protocol {version}. This desktop app uses protocol {PROTOCOL_VERSION}.",
                    named(*at)
                ),
                if *version > PROTOCOL_VERSION {
                    "Install a newer version of perch desktop, then reconnect.".to_string()
                } else {
                    "Update the daemon for this environment, then try again.".to_string()
                },
            ],
            Some(*at),
        ),
        Page::Choose(why) => ("Choose an environment".to_string(), vec![escape(why)], None),
    };
    let skip = match page {
        Page::Connecting(at) | Page::Unreachable(at, _) | Page::Incompatible(at, _) => Some(*at),
        Page::Choose(_) => None,
    };
    let mut items = String::new();
    let choosing = matches!(page, Page::Choose(_));
    if let Some(url) = local.filter(|_| choosing && local::offers_local(targets)) {
        items.push_str(&format!(
            "<li><a href=\"/local\"><b>Use perch on this computer</b><span>{}</span></a></li>",
            escape(url.as_str())
        ));
    }
    if updates && matches!(page, Page::Incompatible(_, version) if *version > PROTOCOL_VERSION) {
        items.push_str("<li><a href=\"/update\"><b>Check for desktop updates</b></a></li>");
    }
    if let Some(at) = retry {
        items.push_str(&format!(
            "<li><a href=\"{}\"><b>Try again</b><span>{}</span></a></li>",
            link(&targets[at].name),
            named(at)
        ));
    }
    for (at, t) in targets.iter().enumerate() {
        if skip == Some(at) {
            continue;
        }
        items.push_str(&match &t.url {
            Ok(_) => format!(
                "<li><a href=\"{}\"><b>{}</b><span>{}</span></a></li>",
                link(&t.name),
                named(at),
                address(at)
            ),
            Err(_) => format!(
                "<li><div class=\"off\"><b>{}</b><span>{}</span></div></li>",
                named(at),
                address(at)
            ),
        });
    }
    let text: String = text.iter().map(|t| format!("<p>{t}</p>")).collect();
    // Adds a remote environment to environments.toml; the window turns the
    // submit into the addition, nothing is sent anywhere.
    let form = if choosing {
        "<form action=\"/add\" method=\"get\"><h2>Add an environment</h2>\
         <label>Name<input name=\"name\" required maxlength=\"64\" \
         pattern=\"[A-Za-z0-9_\\-]+\" placeholder=\"vps\" autocomplete=\"off\"></label>\
         <label>Address<input name=\"url\" type=\"url\" required \
         placeholder=\"https://vps.example.ts.net\" autocomplete=\"off\"></label>\
         <button type=\"submit\">Add</button></form>"
    } else {
        ""
    };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>perch</title><style>{STYLE}</style></head><body><main>\
         <h1>{title}</h1>{text}<ul>{items}</ul>{form}</main></body></html>"
    )
}

/// Serve the app's own page to the window that shows it, and nobody else.
pub fn serve(app: &AppHandle, label: &str, request: &Request<Vec<u8>>) -> Response<Vec<u8>> {
    let html = app.try_state::<Shell>().and_then(|shell| {
        let state = shell.state();
        match &state.window {
            Some((l, Content::Page(page))) if l == label && request.uri().path() == "/" => {
                Some(render(
                    &shell.targets,
                    page,
                    update::available(app),
                    state.local.as_ref(),
                ))
            }
            _ => None,
        }
    });
    let (status, body) = match html {
        Some(html) => (StatusCode::OK, html.into_bytes()),
        None => (StatusCode::NOT_FOUND, Vec::new()),
    };
    let mut response = Response::new(body);
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; \
             frame-ancestors 'none'",
        ),
    );
    response
}

/// Every URL a window may be granted something for.
pub fn origins(catalog: &Catalog) -> Vec<Url> {
    catalog
        .targets
        .iter()
        .filter_map(|t| t.url.clone().ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(name: &str, url: &str) -> Target {
        Target {
            name: name.to_string(),
            url: target::parse_url(url).map_err(|e| e.to_string()),
            default: false,
        }
    }

    #[test]
    fn only_the_microphone_is_granted() {
        assert!(matches!(
            permission(PermissionKind::Microphone),
            PermissionResponse::Allow
        ));
        for kind in [
            PermissionKind::Camera,
            PermissionKind::DisplayCapture,
            PermissionKind::Geolocation,
            PermissionKind::Notifications,
            PermissionKind::ClipboardRead,
            PermissionKind::Other,
        ] {
            assert!(matches!(permission(kind), PermissionResponse::Deny));
        }
    }

    #[test]
    fn every_origin_keeps_its_own_cookies() {
        let store = |s| store_name(&target::parse_url(s).unwrap());
        // The same daemon written twice is one origin: one login.
        assert_eq!(
            store("https://vps.example.net/#pair=X"),
            store("wss://vps.example.net/")
        );
        let mut names = [
            "http://127.0.0.1:7878",
            "http://127.0.0.1:7979",
            "https://box.example.net",
            "https://box.example.net:8443",
            "https://a-b.example:8443",
            "https://a.b-example:8443",
        ]
        .map(store)
        .to_vec();
        assert!(
            names[0].starts_with("http---127-0-0-1-7878-"),
            "{}",
            names[0]
        );
        assert!(names.iter().all(|n| n.len() <= 57));
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 6);
        let id = |s| store_id(&target::parse_url(s).unwrap());
        assert_ne!(id("http://127.0.0.1:7878"), id("http://127.0.0.1:7979"));
        // Kept across builds: a changed hash would log every daemon out.
        assert_eq!(fnv(0, "a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn a_report_remembers_since_when_it_is_offline() {
        let now = Instant::now();
        let mut health = Health::default();
        assert!(health.stale(now));
        health.record(&Err("refused".into()), now, 100);
        health.record(&Err("timeout".into()), now, 200);
        assert_eq!((health.online, health.since), (Some(false), Some(100)));
        assert_eq!(health.error, "timeout");
        assert!(!health.stale(now));
        assert!(health.stale(now + FRESH));
        health.record(
            &Ok(health::Probe {
                ms: 7,
                protocol: None,
            }),
            now,
            300,
        );
        assert_eq!(
            (health.online, health.ms, health.since),
            (Some(true), Some(7), None)
        );
    }

    #[test]
    fn the_list_names_environments_and_never_their_urls() {
        let shell = Shell::new(
            vec![
                target("vps", "https://vps.example.net/#pair=SECRET"),
                target("bad", "http://10.0.0.1"),
            ],
            PathBuf::new(),
        );
        shell.state().window = Some(("env-1".into(), Content::Daemon(0)));
        let json = serde_json::to_string(&shell.view(Instant::now())).unwrap();
        for hidden in ["example", "SECRET", "10.0.0.1", "loopback"] {
            assert!(!json.contains(hidden), "{json}");
        }
        assert!(json.contains(r#""name":"vps","default":false,"current":true,"switchable":true"#));
        assert!(json.contains(r#""state":"invalid""#));
        assert_eq!(shell.menu_entries(), [("vps".to_string(), true)]);
    }

    #[test]
    fn a_page_switches_at_most_every_two_seconds() {
        let start = Instant::now();
        let mut last = None;
        assert!(page_may_switch(&mut last, start));
        assert!(!page_may_switch(
            &mut last,
            start + Duration::from_millis(1999)
        ));
        assert!(page_may_switch(&mut last, start + PAGE_SWITCH_GAP));
    }

    #[test]
    fn a_page_can_not_override_the_users_switch() {
        let mut state = State::default();
        let page = state.request(By::Page).unwrap();
        let user = state.request(By::User).unwrap();
        assert!(user > page);
        assert_eq!(state.request(By::Page), None);
        assert_eq!(state.wanted, user);
        // The user may change their mind.
        assert!(state.request(By::User).is_some());
        // Once it has arrived, pages may ask again.
        state.user_pending = false;
        assert!(state.request(By::Page).is_some());
    }

    #[test]
    fn only_the_apps_own_links_switch() {
        let at = |s: &str| page_link(&s.parse().unwrap());
        assert_eq!(at("perch-shell://localhost/"), Some(Link::Page));
        assert_eq!(at("perch-shell://localhost/update"), Some(Link::Update));
        assert_eq!(
            at("http://perch-shell.localhost/update"),
            Some(Link::Update)
        );
        assert_eq!(at("https://example.net/update"), None);
        for name in ["vps", "127.0.0.1", "localhost (2)", "[::1]"] {
            let url: Url = PAGE.parse::<Url>().unwrap().join(&link(name)).unwrap();
            assert_eq!(page_link(&url), Some(Link::Go(name.to_string())), "{url}");
        }
        assert_eq!(
            at("http://perch-shell.localhost/go/767073"),
            Some(Link::Go("vps".into()))
        );
        for url in [
            "https://perch-shell.localhost/go/767073",
            "perch-shell://elsewhere/go/767073",
            "https://example.net/go/767073",
            "perch-shell://localhost/go/zz",
            "perch-shell://localhost/go/7",
            "perch-shell://localhost/other",
            "perch-shell://localhost/go/767073?x",
            "file:///go/767073",
        ] {
            assert_eq!(at(url), None, "{url}");
        }
    }

    #[test]
    fn the_page_links_to_the_local_daemon_and_the_form() {
        let at = |s: &str| page_link(&s.parse().unwrap());
        assert_eq!(at("perch-shell://localhost/local"), Some(Link::Local));
        assert_eq!(at("http://perch-shell.localhost/local"), Some(Link::Local));
        assert_eq!(at("perch-shell://localhost/local?x=1"), None);
        assert_eq!(
            at("perch-shell://localhost/add?name=vps&url=https%3A%2F%2Fvps.example.net"),
            Some(Link::Add {
                name: "vps".into(),
                url: "https://vps.example.net".into()
            })
        );
        assert_eq!(
            at("http://perch-shell.localhost/add?name=a+b&url=x"),
            Some(Link::Add {
                name: "a b".into(),
                url: "x".into()
            })
        );
        for url in [
            "perch-shell://localhost/add",
            "perch-shell://localhost/add?name=vps",
            "perch-shell://localhost/add?name=a&url=b&name=c",
            "perch-shell://localhost/add?name=a&url=b&extra=1",
            "perch-shell://localhost/add?name=a&url=b#x",
            "https://example.net/add?name=a&url=b",
            "perch-shell://elsewhere/add?name=a&url=b",
        ] {
            assert_eq!(at(url), None, "{url}");
        }
    }

    #[test]
    fn only_an_empty_choice_offers_this_computer() {
        let local = target::parse_url("http://127.0.0.1:7878").unwrap();
        let choose = Page::Choose("There are no environments yet.".into());
        let html = render(&[], &choose, false, Some(&local));
        assert!(html.contains("Use perch on this computer"), "{html}");
        assert!(html.contains("href=\"/local\""));
        assert!(html.contains("http://127.0.0.1:7878/"));
        assert!(html.contains("action=\"/add\""));
        assert!(!html.contains("<script"));
        // Without an answer from it, only the form.
        let html = render(&[], &choose, false, None);
        assert!(!html.contains("/local"));
        assert!(html.contains("action=\"/add\""));
        // Never in place of a configured environment, even one that fails.
        let targets = [target("vps", "https://vps.example.net")];
        let unreachable = Page::Unreachable(0, "refused".into());
        let html = render(&targets, &unreachable, false, Some(&local));
        assert!(!html.contains("/local"));
        assert!(!html.contains("action=\"/add\""));
        let no_default = Page::Choose("There is no `default`".into());
        let html = render(&targets, &no_default, false, Some(&local));
        assert!(!html.contains("/local"));
        assert!(html.contains("action=\"/add\""));
    }

    #[test]
    fn a_mismatch_has_its_own_page_with_retry_and_other_environments() {
        let targets = [
            target("vps", "https://vps.example.net/#pair=SECRET"),
            target("pc", "http://127.0.0.1:7878"),
        ];
        for (version, title) in [
            (PROTOCOL_VERSION + 1, "Update perch desktop"),
            (PROTOCOL_VERSION - 1, "Update the perch daemon"),
        ] {
            let probe = Ok(health::Probe {
                ms: 5,
                protocol: Some(version),
            });
            let Content::Page(page) = Content::after_probe(0, probe) else {
                panic!("an incompatible daemon got a remote webview");
            };
            let html = render(&targets, &page, true, None);
            assert_eq!(
                html.contains("Check for desktop updates"),
                version > PROTOCOL_VERSION
            );
            assert!(!render(&targets, &page, false, None).contains("Check for desktop updates"));
            assert!(html.contains(title));
            assert!(html.contains(&format!("vps uses protocol {version}")));
            assert!(html.contains("Try again"));
            assert!(html.contains(&link("pc")));
            assert!(!html.contains("<script"));
            assert!(!html.contains("SECRET"));
        }
        for protocol in [Some(PROTOCOL_VERSION), None] {
            let probe = Ok(health::Probe { ms: 5, protocol });
            assert_eq!(Content::after_probe(0, probe), Content::Daemon(0));
        }
    }

    #[test]
    fn the_unreachable_page_says_so_and_runs_nothing() {
        let targets = [
            target("vps", "https://vps.example.net/#pair=SECRET"),
            target("pc", "http://127.0.0.1:7878"),
        ];
        let html = render(
            &targets,
            &Page::Unreachable(0, "<script>alert(1)</script>".into()),
            false,
            None,
        );
        assert!(html.contains("Can't reach vps"));
        assert!(html.contains("Nothing else was opened"));
        assert!(html.contains(&format!("href=\"{}\"", link("vps"))));
        assert!(html.contains(&format!("href=\"{}\"", link("pc"))));
        assert!(!html.contains("<script"), "{html}");
        assert!(!html.contains("SECRET"), "{html}");
        let choose = render(
            &targets,
            &Page::Choose("There is no `default`".into()),
            false,
            None,
        );
        assert!(choose.contains("Choose an environment"));
    }
}

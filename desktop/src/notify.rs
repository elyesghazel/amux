//! Native notifications for rings. The page decides when an agent is worth one
//! (it knows what is on screen) and hands the shell a pane and two lines of
//! text, which an agent may have chosen: they are cleaned, bounded, never
//! taken as markup, and rate limited here. A click shows the window and tells
//! the page which pane; the shell does nothing else with it.
//!
//! Nothing here blocks or starts a thread: on Linux the shell talks to the
//! notification service from the main loop, on Windows the toast calls back.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tauri::{AppHandle, State, Url, WebviewWindow};

use crate::shell;
use crate::tray::{clean, show_window};

/// Whether this build can notify; the page is told, and asks only then.
pub const SUPPORTED: bool = cfg!(any(target_os = "linux", windows));

const MAX_TITLE: usize = 96;
const MAX_BODY: usize = 240;
/// A burst of agents asking at once, then one notification per `REFILL`.
const BURST: u32 = 6;
const REFILL: Duration = Duration::from_secs(2);

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Notice {
    pane: u32,
    title: String,
    body: String,
}

/// The notification as it may be shown.
fn checked(notice: Notice) -> Notice {
    let title = clean(&notice.title, MAX_TITLE);
    Notice {
        pane: notice.pane,
        title: if title.is_empty() {
            "perch".to_string()
        } else {
            title
        },
        body: clean(&notice.body, MAX_BODY),
    }
}

/// The script that tells the page a notification was clicked.
fn click_script(pane: u32) -> String {
    format!("window.dispatchEvent(new CustomEvent('perch-open', {{ detail: {pane} }}));")
}

#[derive(Debug)]
struct Bucket {
    left: u32,
    since: Instant,
}

impl Bucket {
    fn new(now: Instant) -> Self {
        Bucket {
            left: BURST,
            since: now,
        }
    }

    fn take(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.since);
        let new = (elapsed.as_millis() / REFILL.as_millis()).min(u128::from(BURST)) as u32;
        if new > 0 {
            self.left = (self.left + new).min(BURST);
            self.since = now;
        }
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
        true
    }
}

pub struct Notifier {
    bucket: Mutex<Bucket>,
}

impl Notifier {
    pub fn new() -> Self {
        Notifier {
            bucket: Mutex::new(Bucket::new(Instant::now())),
        }
    }
}

fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// The title with the environment it comes from, which the page can't leave out.
fn named(env: Option<&str>, title: &str) -> String {
    match env {
        Some(env) => clean(&format!("{env}: {title}"), MAX_TITLE),
        None => title.to_string(),
    }
}

/// Where a click on a notification leads: the daemon it came from, since
/// another daemon's pane 3 is another pane.
#[derive(Clone)]
struct Back {
    app: AppHandle,
    from: String,
}

impl Back {
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    fn open(&self, pane: u32) {
        let back = self.clone();
        let run = move || {
            show_window(&back.app);
            shell::notice_clicked(&back.app, &back.from, &click_script(pane));
        };
        if let Err(e) = self.app.run_on_main_thread(run) {
            eprintln!("perch-desktop: can't act on a notification click: {e}");
        }
    }
}

/// The freedesktop notification service, over D-Bus.
#[cfg(target_os = "linux")]
mod system {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use gio::{BusType, DBusCallFlags, DBusConnection, DBusSignalFlags, SignalSubscription};
    use glib::variant::ToVariant;

    use super::{Back, Notice};

    const NAME: &str = "org.freedesktop.Notifications";
    const PATH: &str = "/org/freedesktop/Notifications";
    /// A service that doesn't answer costs a pending call this long.
    const TIMEOUT_MS: i32 = 5_000;
    const MAX_SHOWN: usize = 128;

    /// For services that read the body as markup: nothing in it is.
    pub fn escape(body: &str) -> String {
        body.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    }

    struct Entry<T> {
        id: u32,
        pane: u32,
        from: String,
        to: T,
    }

    /// The notifications that are up, newest last, never more than
    /// `MAX_SHOWN`: a service that reports no closing can't grow it.
    pub struct Shown<T>(VecDeque<Entry<T>>);

    impl<T> Default for Shown<T> {
        fn default() -> Self {
            Shown(VecDeque::new())
        }
    }

    impl<T: Clone> Shown<T> {
        /// The notification a pane's next one replaces, or 0 for none.
        pub fn replaces(&self, from: &str, pane: u32) -> u32 {
            self.0
                .iter()
                .find(|e| e.pane == pane && e.from == from)
                .map_or(0, |e| e.id)
        }

        pub fn add(&mut self, id: u32, from: &str, pane: u32, to: T) {
            self.0
                .retain(|e| e.id != id && (e.pane != pane || e.from != from));
            if self.0.len() >= MAX_SHOWN {
                self.0.pop_front();
            }
            self.0.push_back(Entry {
                id,
                pane,
                from: from.to_string(),
                to,
            });
        }

        pub fn clicked(&self, id: u32) -> Option<(u32, T)> {
            self.0
                .iter()
                .find(|e| e.id == id)
                .map(|e| (e.pane, e.to.clone()))
        }

        pub fn closed(&mut self, id: u32) {
            self.0.retain(|e| e.id != id);
        }

        #[cfg(test)]
        pub fn len(&self) -> usize {
            self.0.len()
        }
    }

    struct Service {
        bus: DBusConnection,
        _signals: [SignalSubscription; 2],
    }

    thread_local! {
        // Everything below runs on the main thread, where the main loop
        // delivers replies and signals.
        static SERVICE: RefCell<Option<Service>> = const { RefCell::new(None) };
        static SHOWN: RefCell<Shown<Back>> = RefCell::default();
    }

    /// Signals of the service alone: GLib checks the sender against the
    /// owner of the name, so another program on the bus can't fake a click.
    fn listen(bus: &DBusConnection, member: &str) -> SignalSubscription {
        bus.subscribe_to_signal(
            Some(NAME),
            Some(NAME),
            Some(member),
            Some(PATH),
            None,
            DBusSignalFlags::NONE,
            |signal| match signal.signal_name {
                "ActionInvoked" => {
                    let Some((id, action)) = signal.parameters.get::<(u32, String)>() else {
                        return;
                    };
                    // `default` is a click on the notification itself.
                    if action == "default"
                        && let Some((pane, back)) = SHOWN.with_borrow(|s| s.clicked(id))
                    {
                        back.open(pane);
                    }
                }
                _ => {
                    if let Some((id, _)) = signal.parameters.get::<(u32, u32)>() {
                        SHOWN.with_borrow_mut(|s| s.closed(id));
                    }
                }
            },
        )
    }

    fn connection() -> Result<DBusConnection, glib::Error> {
        SERVICE.with_borrow_mut(|service| {
            if let Some(s) = service.as_ref().filter(|s| !s.bus.is_closed()) {
                return Ok(s.bus.clone());
            }
            let bus = gio::bus_get_sync(BusType::Session, gio::Cancellable::NONE)?;
            // The app outlives a restarted session bus.
            bus.set_exit_on_close(false);
            *service = Some(Service {
                _signals: [
                    listen(&bus, "ActionInvoked"),
                    listen(&bus, "NotificationClosed"),
                ],
                bus: bus.clone(),
            });
            Ok(bus)
        })
    }

    fn failed(e: &glib::Error) {
        eprintln!("perch-desktop: can't show a notification: {e}");
    }

    fn call(
        bus: &DBusConnection,
        method: &str,
        args: Option<&glib::Variant>,
        done: impl FnOnce(Result<glib::Variant, glib::Error>) + 'static,
    ) {
        bus.call(
            Some(NAME),
            PATH,
            NAME,
            method,
            args,
            None,
            DBusCallFlags::NONE,
            TIMEOUT_MS,
            gio::Cancellable::NONE,
            done,
        );
    }

    fn notify(bus: &DBusConnection, notice: Notice, back: Back, markup: bool) {
        let body = if markup {
            escape(&notice.body)
        } else {
            notice.body.clone()
        };
        let replaces = SHOWN.with_borrow(|s| s.replaces(&back.from, notice.pane));
        let hints = std::collections::HashMap::<String, glib::Variant>::new();
        let args = (
            "perch",
            replaces,
            "",
            notice.title.as_str(),
            body.as_str(),
            vec!["default", "Open"],
            hints,
            -1i32,
        )
            .to_variant();
        call(bus, "Notify", Some(&args), move |reply| match reply {
            Ok(reply) => {
                if let Some((id,)) = reply.get::<(u32,)>() {
                    SHOWN.with_borrow_mut(|s| s.add(id, &back.from.clone(), notice.pane, back));
                }
            }
            Err(e) => failed(&e),
        });
    }

    /// Must run on the main thread.
    pub fn send(notice: Notice, back: Back) {
        let bus = match connection() {
            Ok(bus) => bus,
            Err(e) => return failed(&e),
        };
        let next = bus.clone();
        call(&bus, "GetCapabilities", None, move |reply| match reply {
            Ok(reply) => {
                // Unknown counts as markup: showing `&lt;` beats a link.
                let markup = reply
                    .get::<(Vec<String>,)>()
                    .is_none_or(|(c,)| c.iter().any(|c| c == "body-markup"));
                notify(&next, notice, back, markup);
            }
            Err(e) => failed(&e),
        });
    }
}

/// Windows toasts. The click comes back as a callback while the app runs.
#[cfg(windows)]
mod system {
    use tauri_winrt_notification::Toast;

    use super::{Back, Notice};

    /// Must run on the main thread.
    pub fn send(notice: Notice, back: Back) {
        // An installed app notifies under its own name; a build run from the
        // target folder has none registered with Windows.
        let app_id = if cfg!(debug_assertions) {
            Toast::POWERSHELL_APP_ID.to_string()
        } else {
            back.app.config().identifier.clone()
        };
        let pane = notice.pane;
        let shown = Toast::new(&app_id)
            .title(&notice.title)
            .text1(&notice.body)
            .on_activated(move |_| {
                back.open(pane);
                Ok(())
            })
            .show();
        if let Err(e) = shown {
            eprintln!("perch-desktop: can't show a notification: {e}");
        }
    }
}

/// Not built for other systems yet; the page is not offered it (`SUPPORTED`).
#[cfg(not(any(target_os = "linux", windows)))]
mod system {
    use super::{Back, Notice};

    pub fn send(_: Notice, _: Back) {}
}

#[tauri::command]
pub fn desktop_notify(
    app: AppHandle,
    window: WebviewWindow,
    notifier: State<'_, Notifier>,
    notice: Notice,
) -> Result<(), String> {
    if !SUPPORTED {
        return Err("there are no notifications on this system".to_string());
    }
    if !shell::is_daemon_window(&app, window.label()) {
        return Err("not the window on screen".to_string());
    }
    let from = origin(&window.url().map_err(|e| e.to_string())?);
    let allowed = notifier
        .bucket
        .lock()
        .is_ok_and(|mut b| b.take(Instant::now()));
    if !allowed {
        return Err("too many notifications".to_string());
    }
    let mut notice = checked(notice);
    notice.title = named(shell::name_among_several(&app).as_deref(), &notice.title);
    let back = Back {
        app: app.clone(),
        from,
    };
    app.run_on_main_thread(move || system::send(notice, back))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_is_bounded_and_cleaned() {
        let notice = checked(Notice {
            pane: 7,
            title: "a\nb\u{202e}c\u{e0041}\u{ad}d".into(),
            body: "x".repeat(5000),
        });
        assert_eq!(notice.title, "a b c  d");
        assert_eq!(notice.body.len(), MAX_BODY);
        assert_eq!(checked(Notice::default()).title, "perch");
    }

    #[test]
    fn the_title_names_the_environment() {
        assert_eq!(named(Some("pc"), "vps: done"), "pc: vps: done");
        assert_eq!(named(None, "done"), "done");
        assert_eq!(
            named(Some("pc"), &"x".repeat(200)).chars().count(),
            MAX_TITLE
        );
    }

    #[test]
    fn the_page_can_not_flood_the_desktop() {
        let start = Instant::now();
        let mut bucket = Bucket::new(start);
        assert!((0..BURST).all(|_| bucket.take(start)));
        assert!(!bucket.take(start));
        assert!(!bucket.take(start + REFILL / 2));
        assert!(bucket.take(start + REFILL));
        assert!(!bucket.take(start + REFILL));
        let later = start + Duration::from_secs(3600);
        assert!((0..BURST).all(|_| bucket.take(later)));
        assert!(!bucket.take(later));
    }

    #[test]
    fn a_click_reaches_the_page_as_the_pane_number() {
        assert_eq!(
            click_script(12),
            "window.dispatchEvent(new CustomEvent('perch-open', { detail: 12 }));"
        );
        let url: Url = "https://box.example.net/x?y#z".parse().unwrap();
        assert_eq!(origin(&url), "https://box.example.net");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_body_is_never_markup() {
        assert_eq!(
            system::escape("<a href=\"x\">R&D</a>"),
            "&lt;a href=\"x\"&gt;R&amp;D&lt;/a&gt;"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pane_has_one_notification_and_the_list_is_bounded() {
        let mut shown = system::Shown::<()>::default();
        shown.add(1, "a", 3, ());
        assert_eq!(shown.replaces("a", 3), 1);
        assert_eq!(shown.replaces("b", 3), 0);
        // Ringing again and again keeps one entry.
        for _ in 0..40 {
            shown.add(1, "a", 3, ());
        }
        assert_eq!(shown.len(), 1);
        assert_eq!(shown.clicked(1), Some((3, ())));
        shown.closed(1);
        assert_eq!(shown.clicked(1), None);
        // A restarted service may hand an id out again.
        shown.add(5, "a", 1, ());
        shown.add(5, "a", 2, ());
        assert_eq!(shown.clicked(5), Some((2, ())));
        for n in 0..1000 {
            shown.add(100 + n, "a", 100 + n, ());
        }
        assert_eq!(shown.len(), 128);
        assert_eq!(shown.clicked(1099), Some((1099, ())));
    }
}

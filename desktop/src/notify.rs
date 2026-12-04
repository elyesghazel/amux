//! Native notifications for rings. The page decides when an agent is worth one
//! (it knows what is on screen) and hands the shell a pane and two lines of
//! text, which an agent may have chosen: they are cleaned, bounded, never
//! taken as markup, and rate limited here. A click shows the window and tells
//! the page which pane; the shell does nothing else with it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tauri::{AppHandle, State, Url, WebviewWindow};

use crate::tray::{clean, show_window};

const MAX_TITLE: usize = 96;
const MAX_BODY: usize = 240;
/// A burst of agents asking at once, then one notification per `REFILL`.
const BURST: u32 = 6;
const REFILL: Duration = Duration::from_secs(2);
/// Threads handing a notification to the system, and threads waiting for a
/// click. A hung notification service costs no more than these.
const MAX_SENDING: usize = 8;
const MAX_WAITING: usize = 16;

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

/// For notification services that read the body as markup: nothing in it is.
#[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
fn escape(body: &str) -> String {
    body.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The script that tells the page a notification was clicked.
#[cfg_attr(target_os = "macos", allow(dead_code))]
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

/// One of a bounded number of places, given back when dropped.
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(count: &Arc<AtomicUsize>, max: usize) -> Option<Slot> {
        if count.fetch_add(1, Ordering::SeqCst) < max {
            return Some(Slot(count.clone()));
        }
        count.fetch_sub(1, Ordering::SeqCst);
        None
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Notification ids by the origin and pane they were shown for.
type Shown = Arc<Mutex<HashMap<(String, u32), u32>>>;

pub struct Notifier {
    bucket: Mutex<Bucket>,
    sending: Arc<AtomicUsize>,
    waiting: Arc<AtomicUsize>,
    /// The notification each pane has up, so its next one replaces it.
    shown: Shown,
}

impl Notifier {
    pub fn new() -> Self {
        Notifier {
            bucket: Mutex::new(Bucket::new(Instant::now())),
            sending: Arc::default(),
            waiting: Arc::default(),
            shown: Arc::default(),
        }
    }
}

/// Show the window and open the pane, unless the window has since moved to
/// another daemon, where the same number is another pane.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn clicked(app: &AppHandle, window: &WebviewWindow, from: &str, pane: u32) {
    let (window, handle) = (window.clone(), app.clone());
    let from = from.to_string();
    let run = move || {
        show_window(&handle);
        if window.url().is_ok_and(|url| origin(&url) == from)
            && let Err(e) = window.eval(click_script(pane))
        {
            eprintln!("perch-desktop: can't pass a notification click to the page: {e}");
        }
    };
    if let Err(e) = app.run_on_main_thread(run) {
        eprintln!("perch-desktop: can't act on a notification click: {e}");
    }
}

fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// What a notification needs to find its way back to the window.
struct Delivery {
    notice: Notice,
    /// The origin the window was on when the page asked.
    from: String,
    app: AppHandle,
    window: WebviewWindow,
    #[cfg_attr(not(all(unix, not(target_os = "macos"))), allow(dead_code))]
    shown: Shown,
    waiting: Arc<AtomicUsize>,
    sending: Slot,
}

fn notification(notice: &Notice) -> notify_rust::Notification {
    let mut n = notify_rust::Notification::new();
    n.appname("perch").summary(&notice.title);
    n
}

fn show_failed(e: notify_rust::error::Error) {
    eprintln!("perch-desktop: can't show a notification: {e}");
}

/// Hand it to the notification service and wait for what happens to it.
/// Blocks, so it runs on its own thread.
#[cfg(all(unix, not(target_os = "macos")))]
fn deliver(d: Delivery) {
    // Unknown counts as markup: showing `&lt;` beats rendering a link.
    let markup = notify_rust::get_capabilities()
        .map(|c| c.iter().any(|c| c == "body-markup"))
        .unwrap_or(true);
    let mut n = notification(&d.notice);
    if markup {
        n.body(&escape(&d.notice.body));
    } else {
        n.body(&d.notice.body);
    }
    // `default` is a click on the notification itself.
    n.action("default", "Open");
    let key = (d.from.clone(), d.notice.pane);
    if let Some(id) = d.shown.lock().ok().and_then(|s| s.get(&key).copied()) {
        n.id(id);
    }
    let handle = match n.show() {
        Ok(handle) => handle,
        Err(e) => return show_failed(e),
    };
    if let Ok(mut shown) = d.shown.lock() {
        shown.insert(key, handle.id());
    }
    drop(d.sending);
    // With every place taken it stays up, only a click does nothing.
    let Some(_waiting) = Slot::take(&d.waiting, MAX_WAITING) else {
        return;
    };
    handle.wait_for_action(|action| {
        if action == "default" {
            clicked(&d.app, &d.window, &d.from, d.notice.pane);
        }
    });
}

#[cfg(windows)]
fn deliver(d: Delivery) {
    let mut n = notification(&d.notice);
    n.body(&d.notice.body);
    // An installed app notifies under its own name; a build run from the
    // target folder has none registered with Windows.
    if !cfg!(debug_assertions) {
        n.app_id(&d.app.config().identifier);
    }
    let handle = match n.show() {
        Ok(handle) => handle,
        Err(e) => return show_failed(e),
    };
    drop(d.sending);
    let Some(_waiting) = Slot::take(&d.waiting, MAX_WAITING) else {
        return;
    };
    let response = handle.wait_for_response(|response: &notify_rust::NotificationResponse| {
        if response.is_default_action() {
            clicked(&d.app, &d.window, &d.from, d.notice.pane);
        }
    });
    if let Err(e) = response {
        eprintln!("perch-desktop: lost track of a notification: {e}");
    }
}

/// macOS: shown, but a click is not reported back.
#[cfg(target_os = "macos")]
fn deliver(d: Delivery) {
    let mut n = notification(&d.notice);
    n.body(&d.notice.body);
    if let Err(e) = n.show() {
        show_failed(e);
    }
}

#[tauri::command]
pub fn desktop_notify(
    app: AppHandle,
    window: WebviewWindow,
    notifier: State<'_, Notifier>,
    notice: Notice,
) -> Result<(), String> {
    let from = origin(&window.url().map_err(|e| e.to_string())?);
    let allowed = notifier
        .bucket
        .lock()
        .is_ok_and(|mut b| b.take(Instant::now()));
    if !allowed {
        return Err("too many notifications".to_string());
    }
    let Some(sending) = Slot::take(&notifier.sending, MAX_SENDING) else {
        return Err("the notification service is not answering".to_string());
    };
    let notice = checked(notice);
    let delivery = Delivery {
        notice,
        from,
        app,
        window,
        shown: notifier.shown.clone(),
        waiting: notifier.waiting.clone(),
        sending,
    };
    std::thread::Builder::new()
        .name("notify".to_string())
        .spawn(move || deliver(delivery))
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_is_bounded_and_cleaned() {
        let notice = checked(Notice {
            pane: 7,
            title: "a\nb\u{202e}c".into(),
            body: "x".repeat(5000),
        });
        assert_eq!(notice.title, "a b c");
        assert_eq!(notice.body.len(), MAX_BODY);
        assert_eq!(checked(Notice::default()).title, "perch");
        assert_eq!(
            escape("<a href=\"x\">R&D</a>"),
            "&lt;a href=\"x\"&gt;R&amp;D&lt;/a&gt;"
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
    fn places_are_bounded_and_given_back() {
        let count = Arc::new(AtomicUsize::new(0));
        let first = Slot::take(&count, 2).unwrap();
        let _second = Slot::take(&count, 2).unwrap();
        assert!(Slot::take(&count, 2).is_none());
        drop(first);
        assert!(Slot::take(&count, 2).is_some());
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
}

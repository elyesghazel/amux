//! perch desktop: a Tauri window onto the web client a perch daemon serves.
//!
//! The window navigates to the daemon's URL, so the page runs on the daemon's
//! origin under the daemon's own CSP, pairs into the daemon's HttpOnly cookie
//! like a browser tab, and passes the daemon's Origin/Host checks unchanged.
//! The page is remote content: of Tauri it gets two commands, drawing the tray
//! (see `tray`) and showing a notification (see `notify`), no downloads and no device permissions beyond the microphone
//! for dictation, and it can't leave the daemon's origin. Only a new-window
//! link opens in the system browser.

// No console window next to the app on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod notify;
mod target;
mod tray;

use std::time::{Duration, Instant};

use tauri::webview::{NewWindowResponse, PermissionKind, PermissionResponse};
use tauri::{Url, WebviewUrl, WebviewWindowBuilder};

use target::BrowserLimit;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        println!("{}", target::USAGE);
        return;
    }
    let target = match target::from_args(&args, &target::config_dir()) {
        Ok(target) => target,
        Err(e) => {
            eprintln!("perch-desktop: {e:#}");
            std::process::exit(2);
        }
    };

    tauri::Builder::default()
        .manage(notify::Notifier::new())
        .invoke_handler(tauri::generate_handler![
            notify::desktop_notify,
            tray::tray_update
        ])
        .setup(move |app| {
            let daemon = target.url.clone();
            let popup_daemon = target.url.clone();
            let limit = BrowserLimit::new(Duration::from_secs(1));
            let has_tray = tray::create(app.handle())
                .inspect_err(|e| eprintln!("perch-desktop: {e:#}"))
                .is_ok();
            // Without the grant the page is told nothing: it then behaves as
            // it does in a browser.
            let granted = tray::grant(app.handle(), &target.url, has_tray)
                .inspect_err(|e| eprintln!("perch-desktop: {e:#}"))
                .is_ok();
            let mut builder =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::External(target.url.clone()));
            if granted {
                builder = builder.initialization_script(tray::marker(has_tray));
            }
            let window = builder
                .title(format!("perch - {}", target.name))
                .inner_size(1280.0, 800.0)
                .min_inner_size(360.0, 480.0)
                .on_navigation(move |url| target::may_navigate(&daemon, url))
                // `target=_blank` and `window.open` never get a Tauri window.
                .on_new_window(move |url, _| {
                    if limit.opens(&popup_daemon, &url, Instant::now()) {
                        open_external(&url);
                    }
                    NewWindowResponse::Deny
                })
                .on_download(|_, _| false)
                .on_permission_request(|_, kind| permission(kind))
                .build()?;
            enable_microphone(&window)?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("perch-desktop: failed to start the window");
}

/// What the page may use. The microphone, for dictation: only the daemon's own
/// origin ever runs in this window (`on_navigation`, and its CSP allows no
/// frames). Camera, screen capture, location, notifications and the rest: no.
fn permission(kind: PermissionKind) -> PermissionResponse {
    match kind {
        PermissionKind::Microphone => PermissionResponse::Allow,
        _ => PermissionResponse::Deny,
    }
}

/// WebKitGTK ships with `getUserMedia` switched off.
#[cfg(target_os = "linux")]
fn enable_microphone(window: &tauri::WebviewWindow) -> tauri::Result<()> {
    use webkit2gtk::{SettingsExt, WebViewExt};
    window.with_webview(|webview| {
        if let Some(settings) = WebViewExt::settings(&webview.inner()) {
            settings.set_enable_media_stream(true);
        }
    })
}

#[cfg(not(target_os = "linux"))]
fn enable_microphone(_: &tauri::WebviewWindow) -> tauri::Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}

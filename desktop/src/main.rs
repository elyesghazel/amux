//! perch desktop: a Tauri window onto the web client a perch daemon serves.
//!
//! The window navigates to the daemon's URL, so the page runs on the daemon's
//! origin under the daemon's own CSP, pairs into the daemon's HttpOnly cookie
//! like a browser tab, and passes the daemon's Origin/Host checks unchanged.
//! The page is remote content: it gets no Tauri IPC (no capabilities are
//! granted), it can't leave the daemon's origin, and other web links open in
//! the system browser.

// No console window next to the app on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod target;

use tauri::webview::NewWindowResponse;
use tauri::{Url, WebviewUrl, WebviewWindowBuilder};

use target::Navigation;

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
        .setup(move |app| {
            let daemon = target.url.clone();
            let popup_daemon = target.url.clone();
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(target.url.clone()))
                .title(format!("perch - {}", target.name))
                .inner_size(1280.0, 800.0)
                .min_inner_size(360.0, 480.0)
                .on_navigation(move |url| match target::classify(&daemon, url) {
                    Navigation::Allow => true,
                    Navigation::External => {
                        open_external(url);
                        false
                    }
                    Navigation::Block => false,
                })
                // `target=_blank` and `window.open` never get a Tauri window.
                .on_new_window(move |url, _| {
                    if target::classify(&popup_daemon, &url) != Navigation::Block {
                        open_external(&url);
                    }
                    NewWindowResponse::Deny
                })
                .build()?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("perch-desktop: failed to start the window");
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

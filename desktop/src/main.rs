//! perch desktop: Tauri windows onto the web clients perch daemons serve.
//!
//! A window navigates to a daemon's URL, so the page runs on the daemon's
//! origin under the daemon's own CSP, pairs into the daemon's HttpOnly cookie
//! like a browser tab, and passes the daemon's Origin/Host checks unchanged.
//! The page is remote content: of Tauri it gets the tray (see `tray`),
//! notifications (see `notify`), the list of environments and a switch between
//! them (see `shell`), no downloads and no device permissions beyond the
//! microphone for dictation, and it can't leave the daemon's origin. Only a
//! new-window link opens in the system browser.

// No console window next to the app on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod health;
mod local;
mod notify;
#[path = "../../src/protocol_version.rs"]
mod protocol_version;
mod shell;
mod target;
mod tray;
mod update;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("-h" | "--help")) {
        println!("{}", target::USAGE);
        return;
    }
    // A code handed over by the app itself when it paired with this computer's
    // daemon (#100). Taken out before any thread starts, so nothing inherits it.
    let pair_code = std::env::var_os(local::PAIR_ENV);
    if pair_code.is_some() {
        // SAFETY: the process has a single thread at this point.
        unsafe { std::env::remove_var(local::PAIR_ENV) };
    }
    let pair_code = pair_code.and_then(|code| code.into_string().ok());
    let mut catalog = match target::from_args(&args, &target::config_dir()) {
        Ok(catalog) => catalog,
        Err(e) => {
            eprintln!("perch-desktop: {e:#}");
            std::process::exit(2);
        }
    };
    if let Some(code) = pair_code
        && args.is_empty()
        && !catalog.pair_start_with(local::LOCAL_ENV, &code)
    {
        eprintln!("perch-desktop: ignored a pairing code for a non-local environment");
    }
    if let Err(why) = &catalog.start {
        eprintln!("perch-desktop: {why}");
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(update::Updater::default())
        .manage(shell::Shell::new(
            catalog.targets.clone(),
            target::config_dir(),
        ))
        .manage(notify::Notifier::new())
        .register_uri_scheme_protocol(shell::SCHEME, |context, request| {
            shell::serve(context.app_handle(), context.webview_label(), &request)
        })
        .invoke_handler(tauri::generate_handler![
            notify::desktop_notify,
            tray::tray_update,
            shell::environments,
            shell::switch_environment
        ])
        .setup(move |app| {
            let has_tray = tray::create(app.handle())
                .inspect_err(|e| eprintln!("perch-desktop: {e:#}"))
                .is_ok();
            // Without the grant the page is told nothing of the tray and of
            // notifications: it then behaves as it does in a browser.
            let granted = tray::grant(app.handle(), &shell::origins(&catalog), has_tray)
                .inspect_err(|e| eprintln!("perch-desktop: {e:#}"))
                .is_ok();
            if let Err(e) = shell::grant(app.handle(), &catalog.targets) {
                eprintln!("perch-desktop: no environment switcher in the page: {e:#}");
            }
            let offer = shell::Offer {
                tray: has_tray,
                granted,
            };
            shell::start(
                app.handle(),
                catalog.start.clone(),
                offer,
                catalog.pair_on_launch,
            )?;
            update::check(app.handle(), false);
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("perch-desktop: failed to start the window");
}

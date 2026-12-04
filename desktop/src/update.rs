//! Updates belong to the native shell. The feed and signing key are set when
//! packaging the app, independently of any daemon it connects to.

use std::time::Duration;

use anyhow::{Result, ensure};
use serde::Deserialize;
use tauri::async_runtime::{self, Mutex};
use tauri::{AppHandle, Manager, Url};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::{Config, UpdaterExt};

#[derive(Default)]
pub struct Updater(Mutex<()>);

fn trusted_url(url: &Url) -> bool {
    url.scheme() == "https"
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
}

fn signed_feed(config: &Config) -> bool {
    !config.pubkey.trim().is_empty()
        && !config.endpoints.is_empty()
        && config.endpoints.iter().all(trusted_url)
        && config.require_signed_version
        && !config.allow_downgrades
        && !config.dangerous_insecure_transport_protocol
        && !config.dangerous_accept_invalid_certs
        && !config.dangerous_accept_invalid_hostnames
}

/// Linux distro packages and standalone builds are updated by their installer.
pub fn available(app: &AppHandle) -> bool {
    #[cfg(target_os = "linux")]
    if app.env().appimage.is_none() {
        return false;
    }
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|value| Config::deserialize(value).ok())
        .is_some_and(|config| signed_feed(&config))
}

pub fn check(app: &AppHandle, manual: bool) {
    if !available(app) {
        return;
    }
    let app = app.clone();
    async_runtime::spawn(async move {
        let state = app.state::<Updater>();
        let Ok(_busy) = state.0.try_lock() else {
            return;
        };
        if let Err(error) = check_and_install(&app, manual).await {
            eprintln!("perch-desktop: update failed: {error:#}");
            if manual {
                app.dialog()
                    .message("The update could not be completed. Try again or install the latest desktop package.")
                    .title("perch desktop update")
                    .kind(MessageDialogKind::Error)
                    .show(|_| {});
            }
        }
    });
}

async fn check_and_install(app: &AppHandle, manual: bool) -> Result<()> {
    let updater = app
        .updater_builder()
        .timeout(Duration::from_secs(10))
        .configure_client(|client| client.https_only(true))
        .build()?;
    let Some(mut update) = updater.check().await? else {
        if manual {
            app.dialog()
                .message("The update feed has no newer desktop version for this installation.")
                .title("perch desktop update")
                .show(|_| {});
        }
        return Ok(());
    };

    ensure!(
        trusted_url(&update.download_url),
        "the update package needs an HTTPS URL"
    );
    let (answer, mut decision) = async_runtime::channel(1);
    app.dialog()
        .message(format!(
            "Install perch desktop {} and restart the app?",
            update.version
        ))
        .title("perch desktop update")
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Install".into(),
            "Later".into(),
        ))
        .show(move |install| {
            let _ = answer.try_send(install);
        });
    if decision.recv().await != Some(true) {
        return Ok(());
    }

    update.timeout = Some(Duration::from_secs(120));
    if let Err(error) = update.download_and_install(|_, _| {}, || {}).await {
        if !manual {
            // The user approved installation, so even a startup check should
            // report this failure.
            app.dialog()
                .message("The update could not be installed. Reopen perch to try again.")
                .title("perch desktop update")
                .kind(MessageDialogKind::Error)
                .show(|_| {});
        }
        return Err(error.into());
    }
    // Windows hands off to the signed installer, which exits first.
    #[cfg(not(windows))]
    app.request_restart();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_signed_https_feed_can_enable_the_updater() {
        let mut config = Config {
            endpoints: vec!["https://downloads.example.net/latest.json".parse().unwrap()],
            pubkey: "packager key".into(),
            ..Config::default()
        };
        assert!(!signed_feed(&config));
        config.require_signed_version = true;
        assert!(signed_feed(&config));
        config.allow_downgrades = true;
        assert!(!signed_feed(&config));
        config.allow_downgrades = false;
        config.dangerous_accept_invalid_certs = true;
        assert!(!signed_feed(&config));
        config.dangerous_accept_invalid_certs = false;
        config
            .endpoints
            .push("http://downloads.example.net/".parse().unwrap());
        assert!(!signed_feed(&config));
        assert!(!trusted_url(
            &"https://user:pass@downloads.example.net/".parse().unwrap()
        ));
    }
}

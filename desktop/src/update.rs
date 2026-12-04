//! Updates belong to the native shell. The feed and signing key are set when
//! packaging the app, independently of any daemon it connects to.

use std::time::Duration;

use anyhow::{Result, ensure};
use serde::Deserialize;
use tauri::async_runtime::{self, Mutex};
use tauri::{AppHandle, Manager, Url};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::{Config, Update, Updater as TauriUpdater, UpdaterExt};
use ureq::http::{StatusCode, header};
use ureq::tls::{RootCerts, TlsConfig};
use ureq::{Agent, Body};

const MANIFEST_LIMIT: u64 = 256 * 1024;
const INSTALLER_LIMIT: u64 = 256 * 1024 * 1024;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(10);
const INSTALLER_TIMEOUT: Duration = Duration::from_secs(120);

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
fn feed(app: &AppHandle) -> Option<Config> {
    #[cfg(target_os = "linux")]
    if app.env().appimage.is_none() {
        return None;
    }
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|value| Config::deserialize(value).ok())
        .filter(signed_feed)
}

pub fn available(app: &AppHandle) -> bool {
    feed(app).is_some()
}

pub fn check(app: &AppHandle, manual: bool) {
    let Some(config) = feed(app) else {
        return;
    };
    let app = app.clone();
    async_runtime::spawn(async move {
        let state = app.state::<Updater>();
        let Ok(_busy) = state.0.try_lock() else {
            return;
        };
        if let Err(error) = check_and_install(&app, &config.endpoints, manual).await {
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

/// Enforce the limit on the bytes read, even when the response is chunked.
fn read_bounded(body: &mut Body, limit: u64) -> Result<Vec<u8>> {
    ensure!(
        body.content_length().is_none_or(|len| len <= limit),
        "update response exceeds {limit} bytes"
    );
    Ok(body.with_config().limit(limit).read_to_vec()?)
}

fn read_manifest(client: &Agent, url: &Url, updater: &TauriUpdater) -> Result<Option<Update>> {
    let mut response = client
        .get(url.as_str())
        .header(header::ACCEPT, "application/json")
        .call()?;
    if response.status() == StatusCode::NO_CONTENT {
        return Ok(None);
    }
    ensure!(
        response.status() == StatusCode::OK,
        "unexpected manifest response status"
    );
    let bytes = read_bounded(response.body_mut(), MANIFEST_LIMIT)?;
    Ok(updater.restore_update(serde_json::from_slice(&bytes)?)?)
}

fn fetch_update(
    client: &Agent,
    endpoints: &[Url],
    updater: &TauriUpdater,
) -> Result<Option<Update>> {
    let mut outcome = Ok(None);
    for url in endpoints {
        outcome = read_manifest(client, url, updater);
        if outcome.is_ok() {
            break;
        }
    }
    outcome
}

fn install(client: &Agent, update: Update) -> Result<()> {
    let mut response = client
        .get(update.download_url.as_str())
        .header(header::ACCEPT, "application/octet-stream")
        .config()
        .timeout_global(Some(INSTALLER_TIMEOUT))
        .build()
        .call()?;
    ensure!(
        response.status() == StatusCode::OK,
        "unexpected installer response status"
    );
    let bytes = read_bounded(response.body_mut(), INSTALLER_LIMIT)?;
    // The updater verifies the bytes and signed version before touching the app.
    update.install(bytes)?;
    Ok(())
}

async fn check_and_install(app: &AppHandle, endpoints: &[Url], manual: bool) -> Result<()> {
    let client: Agent = Agent::config_builder()
        .https_only(true)
        .timeout_global(Some(MANIFEST_TIMEOUT))
        .user_agent(concat!("perch-desktop/", env!("CARGO_PKG_VERSION")))
        .tls_config(
            TlsConfig::builder()
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .into();
    let updater = app.updater()?;
    let request = client.clone();
    let endpoints = endpoints.to_vec();
    let update =
        async_runtime::spawn_blocking(move || fetch_update(&request, &endpoints, &updater))
            .await??;
    let Some(update) = update else {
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

    if let Err(error) = async_runtime::spawn_blocking(move || install(&client, update)).await? {
        if !manual {
            // The user approved installation, so even a startup check should
            // report this failure.
            app.dialog()
                .message("The update could not be installed. Reopen perch to try again.")
                .title("perch desktop update")
                .kind(MessageDialogKind::Error)
                .show(|_| {});
        }
        return Err(error);
    }
    // Windows hands off to the signed installer, which exits first.
    #[cfg(not(windows))]
    app.request_restart();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_fixture(message: &'static [u8], limit: u64) -> Result<Vec<u8>> {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            stream.write_all(message).unwrap();
        });
        let client: Agent = Agent::config_builder()
            .proxy(None)
            .timeout_global(Some(MANIFEST_TIMEOUT))
            .build()
            .into();
        let mut response = client.get(format!("http://{addr}/")).call()?;
        let result = read_bounded(response.body_mut(), limit);
        server.join().unwrap();
        result
    }

    #[test]
    fn response_limits_apply_with_or_without_a_content_length() {
        let chunked =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n2\r\ncd\r\n0\r\n\r\n";
        assert_eq!(read_fixture(chunked, 4).unwrap(), b"abcd");
        assert!(matches!(
            read_fixture(chunked, 3)
                .unwrap_err()
                .downcast::<ureq::Error>(),
            Ok(ureq::Error::BodyExceedsLimit(3))
        ));
        let advertised = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n";
        assert!(
            read_fixture(advertised, 3)
                .unwrap_err()
                .to_string()
                .contains("exceeds 3 bytes")
        );
    }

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

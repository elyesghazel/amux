//! `perch pair` and `perch devices`: issue codes and manage devices through the
//! local daemon, and the client side of the exchange (`perch pair --redeem`).

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use qrcode::QrCode;
use qrcode::render::unicode::Dense1x2;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Scope;
use crate::environments;
use crate::ipc::{self, Request};

const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

fn flag(args: &[String], name: &str) -> Result<Option<String>> {
    match args.iter().position(|arg| arg == name) {
        Some(index) => args
            .get(index + 1)
            .cloned()
            .map(Some)
            .with_context(|| format!("{name} needs a value")),
        None => Ok(None),
    }
}

pub fn pair(args: &[String]) -> Result<()> {
    const USAGE: &str = "usage: perch pair --label NAME [--scope full|view]\n       \
                         perch pair --redeem CODE (-e ENV | --url http://127.0.0.1:PORT) [--label NAME]";
    let label = flag(args, "--label")?;
    if let Some(code) = flag(args, "--redeem")? {
        let url = flag(args, "--url")?;
        let env = flag(args, "-e")?;
        let path = environments::path();
        let url = match (&env, url) {
            (None, url) => url.context(USAGE)?,
            (Some(env), url) => {
                ensure!(env != environments::LOCAL, "'local' needs no pairing");
                match (environments::Environments::load()?.envs.remove(env), url) {
                    (Some(known), None) => known.url,
                    (Some(known), Some(url)) => {
                        ensure!(
                            authority(&known.url)? == authority(&url)?,
                            "environment '{env}' points at {}, not {url}",
                            known.url
                        );
                        url
                    }
                    (None, Some(url)) => url,
                    (None, None) => bail!(
                        "no environment '{env}' in {}: pass --url http://127.0.0.1:PORT to add it",
                        path.display()
                    ),
                }
            }
        };
        redeem(&code, &url, label.as_deref())?;
        if let Some(env) = env {
            // Only a successful exchange adds the entry (a no-op if present).
            environments::add(&path, &env, &url)?;
            println!("environment '{env}' -> {url}; attach with: perch -e {env}");
        }
        return Ok(());
    }
    let scope = match flag(args, "--scope")?.as_deref() {
        None | Some("full") => Scope::Full,
        Some("view") => Scope::View,
        Some(other) => bail!("unknown scope '{other}' (full or view)\n{USAGE}"),
    };
    let label = label.context(USAGE)?;
    let reply = ipc::request(&Request::Pair {
        label: Some(label.clone()),
        scope,
    })?;
    let code = reply["code"].as_str().context("daemon sent no code")?;
    let url = reply["url"].as_str().unwrap_or_default();
    let pair_url = reply["pair_url"].as_str().unwrap_or_default();
    let scope = reply["scope"].as_str().unwrap_or("full");
    let qr = QrCode::new(pair_url.as_bytes())?
        .render::<Dense1x2>()
        // Light modules as blocks: scans on the usual dark terminal background.
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build();
    println!("{qr}");
    println!("pairing code for '{label}' ({scope}): {code}");
    println!("single use, expires in 5 minutes");
    println!("  open {pair_url}");
    println!("  or run: perch pair --redeem {code} --url {url}");
    Ok(())
}

pub fn devices(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        None | Some("ls" | "list") => {
            let reply = ipc::request(&Request::Devices)?;
            let devices = reply["devices"].as_array().cloned().unwrap_or_default();
            if devices.is_empty() {
                println!("no paired devices");
                return Ok(());
            }
            println!(
                "{:<24} {:<20} {:<6} {:<10} LAST USED",
                "ID", "LABEL", "SCOPE", "PAIRED"
            );
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            for device in devices {
                let text = |key: &str| device[key].as_str().unwrap_or("-").to_owned();
                let last_used = device["last_used"]
                    .as_u64()
                    .map_or_else(|| "never".into(), |at| ago(now, at));
                println!(
                    "{:<24} {:<20} {:<6} {:<10} {}",
                    text("id"),
                    text("label"),
                    text("scope"),
                    ago(now, device["created"].as_u64().unwrap_or(now)),
                    last_used
                );
            }
            Ok(())
        }
        Some("revoke" | "rm") => {
            let device = args
                .get(1)
                .context("usage: perch devices revoke ID|LABEL")?;
            let reply = ipc::request(&Request::Revoke {
                device: device.clone(),
            })?;
            println!(
                "revoked {} and closed its connections",
                reply["device"].as_str().unwrap_or(device)
            );
            Ok(())
        }
        Some(other) => bail!("unknown devices command '{other}' (ls, revoke)"),
    }
}

fn ago(now: u64, at: u64) -> String {
    match now.saturating_sub(at) {
        0..60 => "just now".into(),
        secs @ 60..3600 => format!("{}m ago", secs / 60),
        secs @ 3600..86400 => format!("{}h ago", secs / 3600),
        secs => format!("{}d ago", secs / 86400),
    }
}

/// `host:port` from `http://host:port[/]` or `ws://host:port[/]`. This client
/// speaks plain HTTP only, so it is for the loopback listener itself.
pub fn authority(url: &str) -> Result<String> {
    let url = url.trim();
    let rest = ["http://", "ws://"]
        .iter()
        .find_map(|scheme| url.strip_prefix(scheme))
        .with_context(|| {
            format!("'{url}': use http://127.0.0.1:PORT or ws://127.0.0.1:PORT (no TLS client yet)")
        })?;
    let authority = rest.split('/').next().unwrap_or_default();
    ensure!(
        !authority.is_empty() && !authority.contains(['?', '#', '@']),
        "'{url}' has no host:port"
    );
    Ok(authority.to_owned())
}

fn redeem(code: &str, url: &str, label: Option<&str>) -> Result<()> {
    let authority = authority(url)?;
    let body = json!({"code": code, "label": label.unwrap_or("perch")}).to_string();
    let mut stream =
        TcpStream::connect(&authority).with_context(|| format!("connecting {authority}"))?;
    stream.set_read_timeout(Some(HTTP_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_TIMEOUT))?;
    write!(
        stream,
        "POST /pair HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let status: u16 = response
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .context("bad HTTP response")?;
    let reply: Value = response
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str(body).ok())
        .unwrap_or(Value::Null);
    if status != 200 {
        bail!(
            "pairing failed ({status}): {}",
            reply["error"].as_str().unwrap_or("no reason given")
        );
    }
    let token = reply["token"].as_str().context("no token in reply")?;
    let path = save_token(&authority, token)?;
    let device = &reply["device"];
    println!(
        "paired as '{}' ({}, {}); token saved to {}",
        device["label"].as_str().unwrap_or("-"),
        device["id"].as_str().unwrap_or("-"),
        device["scope"].as_str().unwrap_or("-"),
        path.display()
    );
    Ok(())
}

#[derive(Default, Serialize, Deserialize)]
struct Tokens {
    /// `host:port` -> device token.
    #[serde(default)]
    tokens: BTreeMap<String, String>,
}

/// Device tokens live in the state dir ($XDG_STATE_HOME/perch, next to
/// devices.toml), never in the config dir: that is often a dotfiles symlink
/// and would end up committed.
fn tokens_path() -> Result<PathBuf> {
    Ok(crate::ipc::state_dir()?.join("tokens.toml"))
}

/// Where older builds saved tokens. Read as a fallback only, never written.
fn legacy_tokens_path() -> PathBuf {
    crate::config::config_dir().join("tokens.toml")
}

fn read_tokens(path: &Path) -> Result<Tokens> {
    match fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Tokens::default()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Store the token keyed by `host:port`: a 0600 file in a 0700 dir, replaced
/// atomically (tempfile + rename).
fn save_token(authority: &str, token: &str) -> Result<PathBuf> {
    let path = tokens_path()?;
    write_token(&path, authority, token)?;
    Ok(path)
}

fn write_token(path: &Path, authority: &str, token: &str) -> Result<()> {
    let mut tokens = read_tokens(path)?;
    tokens.tokens.insert(authority.to_owned(), token.to_owned());
    let dir = path.parent().context("token path has no parent")?;
    if !dir.exists() {
        fs::create_dir_all(dir)?;
        fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(0o600))?;
    tmp.write_all(toml::to_string(&tokens)?.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// The token for `authority` from the state-dir store, else from the legacy
/// config-dir file. The flag says the legacy file supplied it.
fn find_token(path: &Path, legacy: &Path, authority: &str) -> Result<Option<(String, bool)>> {
    if let Some(token) = read_tokens(path)?.tokens.remove(authority) {
        return Ok(Some((token, false)));
    }
    Ok(read_tokens(legacy)?
        .tokens
        .remove(authority)
        .map(|token| (token, true)))
}

/// Tell the user once (a marker in the state dir) to move the legacy file.
fn legacy_hint(path: &Path, legacy: &Path) {
    let Some(marker) = path.parent().map(|dir| dir.join("tokens-legacy-hint")) else {
        return;
    };
    if marker.exists() {
        return;
    }
    eprintln!(
        "perch: device tokens were read from {} (the config dir, which may be a dotfiles \
         symlink). Move them: mv {} {}",
        legacy.display(),
        legacy.display(),
        path.display()
    );
    if let Some(dir) = marker.parent()
        && fs::create_dir_all(dir).is_ok()
    {
        let _ = fs::write(&marker, "");
    }
}

/// The saved token for a daemon, for `perch --url` and `perch -e`.
pub fn load_token(authority: &str) -> Result<String> {
    let path = tokens_path()?;
    let legacy = legacy_tokens_path();
    match find_token(&path, &legacy, authority)? {
        Some((token, from_legacy)) => {
            if from_legacy {
                legacy_hint(&path, &legacy);
            }
            Ok(token)
        }
        None => bail!(
            "no device token for {authority} in {}: run perch pair --redeem CODE --url http://{authority} (or -e ENV)",
            path.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_accepts_plain_loopback_urls_only() {
        assert_eq!(
            authority("http://127.0.0.1:7878").unwrap(),
            "127.0.0.1:7878"
        );
        assert_eq!(authority("ws://127.0.0.1:7878/").unwrap(), "127.0.0.1:7878");
        assert!(authority("https://host.ts.net").is_err());
        assert!(authority("127.0.0.1:7878").is_err());
        assert!(authority("http://user@host:1").is_err());
    }

    #[test]
    fn tokens_live_in_the_state_dir_not_the_config_dir() {
        let path = tokens_path().unwrap();
        assert_eq!(path, crate::ipc::state_dir().unwrap().join("tokens.toml"));
        assert!(!path.starts_with(crate::config::config_dir()));
        assert_eq!(
            legacy_tokens_path(),
            crate::config::config_dir().join("tokens.toml")
        );
    }

    #[test]
    fn token_store_is_private_atomic_and_reads_the_legacy_file_as_fallback() {
        let state = tempfile::tempdir().unwrap();
        let config = tempfile::tempdir().unwrap();
        let path = state.path().join("perch/tokens.toml");
        let legacy = config.path().join("tokens.toml");
        assert_eq!(find_token(&path, &legacy, "127.0.0.1:1").unwrap(), None);

        fs::write(&legacy, "[tokens]\n\"127.0.0.1:1\" = \"old\"\n").unwrap();
        assert_eq!(
            find_token(&path, &legacy, "127.0.0.1:1").unwrap(),
            Some(("old".into(), true))
        );

        write_token(&path, "127.0.0.1:1", "new").unwrap();
        write_token(&path, "127.0.0.1:2", "other").unwrap();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(
            path.parent()
                .unwrap()
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            find_token(&path, &legacy, "127.0.0.1:1").unwrap(),
            Some(("new".into(), false)),
            "the state-dir store wins"
        );
        assert_eq!(
            find_token(&path, &legacy, "127.0.0.1:2").unwrap(),
            Some(("other".into(), false))
        );
        // The legacy file is never rewritten or removed.
        assert_eq!(
            fs::read_to_string(&legacy).unwrap(),
            "[tokens]\n\"127.0.0.1:1\" = \"old\"\n"
        );

        legacy_hint(&path, &legacy);
        assert!(path.with_file_name("tokens-legacy-hint").exists());
    }
}

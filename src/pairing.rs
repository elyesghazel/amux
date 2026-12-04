//! `perch pair` and `perch devices`: issue codes and manage devices through the
//! local daemon, and the client side of the exchange (`perch pair --redeem`).

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::{ErrorKind, Read, Write};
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
use crate::transport::RemoteUrl;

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
    const USAGE: &str = "usage: perch pair --label NAME [--scope full|view] [--json]\n       \
                         perch pair --redeem CODE (-e ENV | --url https://HOST) [--label NAME]";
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
                            RemoteUrl::parse(&known.url)? == RemoteUrl::parse(&url)?,
                            "environment '{env}' points at {}, not {url}",
                            known.url
                        );
                        url
                    }
                    (None, Some(url)) => url,
                    (None, None) => bail!(
                        "no environment '{env}' in {}: pass --url https://HOST to add it",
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
    if args.iter().any(|arg| arg == "--json") {
        // For programs (the desktop app pairs itself with this): no QR, one line.
        println!("{}", code_json(&reply));
        return Ok(());
    }
    let url = reply["url"].as_str().unwrap_or_default();
    let pair_url = reply["pair_url"].as_str().unwrap_or_default();
    let scope = reply["scope"].as_str().unwrap_or("full");
    // A phone cannot open this machine's loopback: no QR for it (#101).
    if loopback_url(pair_url) {
        println!("remote access is off: the link only opens on this machine (perch remote on)");
    } else {
        let qr = QrCode::new(pair_url.as_bytes())?
            .render::<Dense1x2>()
            // Light modules as blocks: scans on the usual dark terminal background.
            .dark_color(Dense1x2::Light)
            .light_color(Dense1x2::Dark)
            .quiet_zone(true)
            .build();
        println!("{qr}");
    }
    println!("pairing code for '{label}' ({scope}): {code}");
    println!("single use, expires in 5 minutes");
    println!("  open {pair_url}");
    println!("  or run: perch pair --redeem {code} --url {url}");
    Ok(())
}

/// Whether `url`'s host is this machine only (loopback, localhost, unspecified).
fn loopback_url(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '#', '?']).next().unwrap_or_default();
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unspecified()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
        }
        Ok(ip) => ip.is_loopback() || ip.is_unspecified(),
        // Shorthand IPv4 that browsers accept (`127.1`, `2130706433`, `0x7f.1`).
        Err(_) => shorthand_ipv4(&host).is_some_and(|v4| v4.is_loopback() || v4.is_unspecified()),
    }
}

/// The WHATWG IPv4 parser's shorthand forms: 1-4 parts, each decimal, `0x` hex
/// or leading-zero octal, the last one filling the remaining bytes.
fn shorthand_ipv4(host: &str) -> Option<std::net::Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return None;
    }
    let mut nums = Vec::with_capacity(parts.len());
    for part in &parts {
        let lower = part.to_ascii_lowercase();
        let n = if let Some(hex) = lower.strip_prefix("0x") {
            if hex.is_empty() {
                0
            } else {
                u64::from_str_radix(hex, 16).ok()?
            }
        } else if lower.len() > 1 && lower.starts_with('0') {
            u64::from_str_radix(&lower[1..], 8).ok()?
        } else {
            lower.parse::<u64>().ok()?
        };
        nums.push(n);
    }
    let (last, head) = nums.split_last()?;
    if head.iter().any(|&n| n > 255) || *last >= 256u64.pow(5 - nums.len() as u32) {
        return None;
    }
    let value = head
        .iter()
        .enumerate()
        .fold(*last, |acc, (i, &n)| acc + (n << (8 * (3 - i))));
    Some(std::net::Ipv4Addr::from(u32::try_from(value).ok()?))
}

/// What `perch pair --json` prints: the code and where to redeem it.
fn code_json(reply: &Value) -> Value {
    json!({
        "code": reply["code"],
        "url": reply["url"],
        "listen": reply["listen"],
        "pair_url": reply["pair_url"],
        "scope": reply["scope"],
    })
}

/// `perch remote [status|on [--method tailscale|local]|off]` (#64).
pub fn remote(args: &[String]) -> Result<()> {
    const USAGE: &str = "usage: perch remote [status | on [--method tailscale|local] | off]";
    let reply = match args.first().map(String::as_str) {
        None | Some("status") => ipc::request(&Request::RemoteStatus)?,
        Some("on") => {
            let method = match flag(args, "--method")?.as_deref() {
                None => None,
                Some("tailscale") => Some(crate::config::RemoteMethod::Tailscale),
                Some("local" | "loopback") => Some(crate::config::RemoteMethod::Loopback),
                Some(other) => bail!("unknown method '{other}'\n{USAGE}"),
            };
            ipc::request(&Request::RemoteSet {
                enabled: true,
                method,
                public_url: None,
            })?
        }
        Some("off") => ipc::request(&Request::RemoteSet {
            enabled: false,
            method: None,
            public_url: None,
        })?,
        Some(_) => bail!(USAGE),
    };
    if reply["ok"] != true {
        bail!(
            "{}",
            reply["error"].as_str().unwrap_or("perch did not answer")
        );
    }
    let method = match reply["method"].as_str() {
        Some("tailscale") => "Tailscale",
        Some("loopback") => "local network only",
        _ => "-",
    };
    if reply["enabled"] == true {
        println!("remote access: on ({method})");
        println!("  url     {}", reply["url"].as_str().unwrap_or("-"));
    } else {
        println!("remote access: off");
    }
    if let Some(listen) = reply["listen"].as_str() {
        println!("  listen  {listen}");
    }
    for note in reply["still_reachable"].as_array().into_iter().flatten() {
        println!("  note: {}", note.as_str().unwrap_or_default());
    }
    if reply["tailscale"]["found"] == false {
        println!(
            "  tailscale: {}",
            reply["tailscale"]["error"].as_str().unwrap_or("not found")
        );
    }
    if reply["enabled"] == true {
        println!("pair a device with: perch pair --label NAME");
    }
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

/// `perch connector link|ls|revoke` (#39).
pub fn connector(args: &[String]) -> Result<()> {
    let (action, client) = match args.first().map(String::as_str) {
        Some("link") => ("link", None),
        None | Some("ls" | "list") => ("ls", None),
        Some("revoke" | "rm") => (
            "revoke",
            Some(
                args.get(1)
                    .context("usage: perch connector revoke ID|LABEL")?
                    .clone(),
            ),
        ),
        Some(other) => bail!("unknown connector command '{other}' (link, ls, revoke)"),
    };
    let reply = ipc::request(&Request::Connector {
        action: action.into(),
        client,
    })?;
    match action {
        "link" => {
            println!(
                "add a custom connector with this URL: {}",
                reply["url"].as_str().unwrap_or("-")
            );
            println!(
                "when it asks, enter this one-time code (valid for 5 minutes, once): {}",
                reply["code"].as_str().unwrap_or("-")
            );
        }
        "revoke" => println!("revoked {}", reply["client"].as_str().unwrap_or("-")),
        _ => {
            println!("connector URL: {}", reply["url"].as_str().unwrap_or("-"));
            let clients = reply["clients"].as_array().cloned().unwrap_or_default();
            if clients.is_empty() {
                println!("no connected clients");
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            for client in clients {
                let text = |key: &str| client[key].as_str().unwrap_or("-").to_owned();
                let last_used = client["last_used"]
                    .as_u64()
                    .map_or_else(|| "never".into(), |at| ago(now, at));
                println!("{:<24} {:<24} {}", text("id"), text("label"), last_used);
            }
        }
    }
    Ok(())
}

fn ago(now: u64, at: u64) -> String {
    match now.saturating_sub(at) {
        0..60 => "just now".into(),
        secs @ 60..3600 => format!("{}m ago", secs / 60),
        secs @ 3600..86400 => format!("{}h ago", secs / 3600),
        secs => format!("{}d ago", secs / 86400),
    }
}

/// Read until the server closes. A TLS peer that closes without close_notify
/// (common behind proxies) ends the response too, once something arrived.
fn read_response(stream: &mut impl Read) -> Result<String> {
    let mut response = Vec::new();
    let mut chunk = [0; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => response.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.kind() == ErrorKind::UnexpectedEof && !response.is_empty() => {
                break;
            }
            Err(error) => return Err(error).context("reading the pairing reply"),
        }
    }
    Ok(String::from_utf8_lossy(&response).into_owned())
}

fn redeem(code: &str, url: &str, label: Option<&str>) -> Result<()> {
    // Parsed first: a plain URL to another machine is refused before any IO.
    let target = RemoteUrl::parse(url)?;
    let authority = target.authority();
    let key = target.token_key();
    let body = json!({"code": code, "label": label.unwrap_or("perch")}).to_string();
    let mut stream = target
        .connect()
        .with_context(|| format!("connecting {target}"))?;
    stream.set_read_timeout(Some(HTTP_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_TIMEOUT))?;
    write!(
        stream,
        "POST /pair HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()?;
    let response = read_response(&mut stream)?;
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
    let path = save_token(&key, token)?;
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
    /// `wss://host[:port]` or `ws://host[:port]` -> device token. Keys from
    /// older builds without a scheme are kept but never match.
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

/// Store the token keyed by `RemoteUrl::token_key`: a 0600 file in a 0700
/// dir, replaced atomically (tempfile + rename).
fn save_token(key: &str, token: &str) -> Result<PathBuf> {
    let path = tokens_path()?;
    write_token(&path, key, token)?;
    Ok(path)
}

fn write_token(path: &Path, key: &str, token: &str) -> Result<()> {
    let mut tokens = read_tokens(path)?;
    tokens.tokens.insert(key.to_owned(), token.to_owned());
    let dir = path.parent().context("token path has no parent")?;
    ipc::ensure_private_dir(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(0o600))?;
    tmp.write_all(toml::to_string(&tokens)?.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

/// The token for `key` from the state-dir store, else from the legacy
/// config-dir file. The flag says the legacy file supplied it.
fn find_token(path: &Path, legacy: &Path, key: &str) -> Result<Option<(String, bool)>> {
    if let Some(token) = read_tokens(path)?.tokens.remove(key) {
        return Ok(Some((token, false)));
    }
    Ok(read_tokens(legacy)?
        .tokens
        .remove(key)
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
        && ipc::ensure_private_dir(dir).is_ok()
    {
        let _ = fs::write(&marker, "");
    }
}

/// The saved token for a daemon (`RemoteUrl::token_key`), for `perch --url`
/// and `perch -e`.
pub fn load_token(key: &str) -> Result<String> {
    let path = tokens_path()?;
    let legacy = legacy_tokens_path();
    match find_token(&path, &legacy, key)? {
        Some((token, from_legacy)) => {
            if from_legacy {
                legacy_hint(&path, &legacy);
            }
            Ok(token)
        }
        None => bail!(
            "no device token for {key} in {}: run perch pair --redeem CODE --url URL (or -e ENV)",
            path.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_pair_links_are_not_shown_as_a_qr() {
        for url in [
            "http://127.0.0.1:7878/#pair=ABCD-EFGH",
            "http://127.3.0.1/#pair=X",
            "http://localhost:7878",
            "http://perch.localhost",
            "http://[::1]:7878/#pair=X",
            "http://0.0.0.0:7878",
            "http://[::ffff:127.0.0.1]:7878",
            "http://a@127.0.0.1:7878",
            "http://a@[::1]",
            "http://127.1:7878",
            "http://2130706433",
            "http://0x7f.1",
            "http://[::ffff:0.0.0.0]",
        ] {
            assert!(loopback_url(url), "{url}");
        }
        for url in [
            "https://box.tail1234.ts.net/#pair=ABCD-EFGH",
            "https://perch.example.com",
            "https://deadbeef.cafe",
            "http://0x7e.1",
            "http://192.168.1.20",
            "http://192.168.1.20:7878/#pair=X",
            "http://[fd7a:115c::1]:7878",
        ] {
            assert!(!loopback_url(url), "{url}");
        }
    }

    #[test]
    fn json_output_carries_only_the_code_and_where_to_redeem_it() {
        let reply = json!({
            "ok": true, "code": "ABCD-EFGH", "url": "http://127.0.0.1:7878",
            "pair_url": "http://127.0.0.1:7878/#pair=ABCD-EFGH", "scope": "full", "extra": 1,
            "listen": "http://127.0.0.1:41234",
        });
        let out = code_json(&reply);
        assert_eq!(out["code"], "ABCD-EFGH");
        assert_eq!(out["listen"], "http://127.0.0.1:41234");
        assert_eq!(out["scope"], "full");
        assert!(out.get("extra").is_none());
        assert!(!out.to_string().contains('\n'));
    }

    #[test]
    fn redeem_refuses_plain_http_to_another_host_before_connecting() {
        // A routable address would be reached if this did any IO.
        let error = redeem("CODE", "http://192.0.2.1:7878", None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("refusing to send a device token"), "{error}");
    }

    #[test]
    fn reply_without_close_notify_still_ends_the_response() {
        struct Truncated(Option<&'static [u8]>);
        impl Read for Truncated {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self.0.take() {
                    Some(data) => {
                        buf[..data.len()].copy_from_slice(data);
                        Ok(data.len())
                    }
                    None => Err(ErrorKind::UnexpectedEof.into()),
                }
            }
        }
        let reply = read_response(&mut Truncated(Some(b"HTTP/1.1 404 Not Found\r\n\r\n"))).unwrap();
        assert!(reply.starts_with("HTTP/1.1 404"));
        assert!(read_response(&mut Truncated(None)).is_err());
    }

    #[test]
    fn tokens_are_keyed_by_scheme_and_old_keys_do_not_match() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("perch/tokens.toml");
        let legacy = state.path().join("legacy.toml");
        let tls = RemoteUrl::parse("https://127.0.0.1:7878").unwrap();
        let plain = RemoteUrl::parse("http://127.0.0.1:7878").unwrap();
        // A pre-scheme key from an older build parses but is never used.
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "[tokens]\n\"127.0.0.1:7878\" = \"old\"\n").unwrap();
        write_token(&path, &tls.token_key(), "secret").unwrap();
        assert_eq!(
            find_token(&path, &legacy, &tls.token_key()).unwrap(),
            Some(("secret".into(), false))
        );
        assert_eq!(
            find_token(&path, &legacy, &plain.token_key()).unwrap(),
            None
        );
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

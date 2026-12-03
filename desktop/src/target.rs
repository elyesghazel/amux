//! Which daemon the window shows, and which URLs belong to it.
//!
//! The app reads the same `environments.toml` as the `perch` CLI
//! (`$PERCH_CONFIG_DIR` or `~/.config/perch`) and applies the same rule:
//! `https://` / `wss://` to any host, plain `http://` / `ws://` only to a
//! loopback host. The window navigates to that URL, so the web client runs on
//! the daemon's own origin.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use tauri::Url;

#[derive(Debug, Deserialize)]
struct Environment {
    url: String,
}

#[derive(Debug, Default, Deserialize)]
struct Environments {
    #[serde(default)]
    default: Option<String>,
    #[serde(flatten)]
    envs: BTreeMap<String, Environment>,
}

/// The daemon a window shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Environment name, or the host for `--url`.
    pub name: String,
    /// Where the window starts (may carry a `#pair=CODE` fragment).
    pub url: Url,
}

pub const USAGE: &str = "usage: perch-desktop [ENV | --url URL]

  ENV        an environment from environments.toml (default: its `default`)
  --url URL  a daemon URL: https://HOST, or http://127.0.0.1:PORT for a local one;
             a pairing link https://HOST/#pair=CODE pairs this app";

/// Parse the command line (without the program name).
pub fn from_args(args: &[String], config_dir: &Path) -> Result<Target> {
    match args {
        [] => from_environments(None, config_dir),
        [flag, url] if flag == "--url" => {
            let url = parse_url(url)?;
            let name = url.host_str().unwrap_or("perch").to_string();
            Ok(Target { name, url })
        }
        [name] if !name.starts_with('-') => from_environments(Some(name), config_dir),
        _ => bail!("{USAGE}"),
    }
}

/// `$PERCH_CONFIG_DIR`, else `~/.config/perch` (as the CLI).
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("PERCH_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("perch")
}

fn from_environments(name: Option<&str>, config_dir: &Path) -> Result<Target> {
    let path = config_dir.join("environments.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let envs: Environments =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let Some(name) = name.map(str::to_string).or(envs.default.clone()) else {
        bail!(
            "no environment given and no `default` in {}\n\n{USAGE}",
            path.display()
        );
    };
    if name == "local" {
        bail!(
            "`local` is the daemon's Unix socket, which a window can't open; run `perch serve` \
             with `[server] listen = \"127.0.0.1:PORT\"` and use --url http://127.0.0.1:PORT"
        );
    }
    let Some(env) = envs.envs.get(&name) else {
        bail!("unknown environment `{name}` in {}", path.display());
    };
    Ok(Target {
        url: parse_url(&env.url).with_context(|| format!("environment `{name}`"))?,
        name,
    })
}

/// A daemon URL as the window loads it: `ws`/`wss` become `http`/`https`,
/// plain http only for loopback, no credentials or query in it.
pub fn parse_url(raw: &str) -> Result<Url> {
    let mut url = Url::parse(raw.trim()).with_context(|| format!("not a URL: {raw}"))?;
    let scheme = match url.scheme() {
        "https" | "wss" => "https",
        "http" | "ws" => "http",
        other => bail!("unsupported scheme `{other}` (use https://, or http:// for loopback)"),
    };
    if url.scheme() != scheme {
        // `Url::set_scheme` refuses some special-to-special switches; rebuild instead.
        let rest = &url.as_str()[url.scheme().len()..];
        url = Url::parse(&format!("{scheme}{rest}"))?;
    }
    ensure!(url.host_str().is_some(), "URL has no host: {raw}");
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "credentials don't go in the URL; pair with a code instead"
    );
    ensure!(
        url.query().is_none(),
        "tokens never go in a query string; use https://HOST/#pair=CODE to pair"
    );
    if scheme == "http" {
        ensure!(
            is_loopback(&url),
            "plain http:// only to 127.0.0.1, ::1 or localhost; use https:// (e.g. tailscale serve)"
        );
    }
    Ok(url)
}

fn is_loopback(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("127.0.0.1" | "[::1]" | "::1" | "localhost")
    )
}

/// Same scheme, host and port: the only pages the window may show.
pub fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// What to do with a navigation the page starts.
#[derive(Debug, PartialEq, Eq)]
pub enum Navigation {
    /// The daemon's own origin: load it in the window.
    Allow,
    /// Another web page: open it in the system browser instead.
    External,
    /// Anything else (file:, data:, custom schemes): drop it.
    Block,
}

pub fn classify(daemon: &Url, url: &Url) -> Navigation {
    if same_origin(daemon, url) || url.as_str() == "about:blank" {
        Navigation::Allow
    } else if matches!(url.scheme(), "http" | "https") {
        Navigation::External
    } else {
        Navigation::Block
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn urls_follow_the_cli_rules() {
        assert_eq!(
            parse_url("wss://vps.example.ts.net").unwrap().as_str(),
            "https://vps.example.ts.net/"
        );
        assert_eq!(
            parse_url("ws://127.0.0.1:7878").unwrap().as_str(),
            "http://127.0.0.1:7878/"
        );
        assert!(parse_url("http://[::1]:7878").is_ok());
        assert!(parse_url("http://localhost:7878/#pair=ABC").is_ok());
        assert!(parse_url("http://vps.example.ts.net").is_err());
        assert!(parse_url("http://192.168.1.5:7878").is_err());
        assert!(parse_url("file:///etc/passwd").is_err());
        assert!(parse_url("https://u:p@host").is_err());
        assert!(parse_url("https://host/?token=x").is_err());
    }

    #[test]
    fn only_the_daemon_origin_stays_in_the_window() {
        let daemon = url("https://vps.example.ts.net/");
        let nav = |s| classify(&daemon, &url(s));
        assert_eq!(nav("https://vps.example.ts.net/#pair=X"), Navigation::Allow);
        assert_eq!(nav("https://vps.example.ts.net:443/x"), Navigation::Allow);
        assert_eq!(
            nav("https://vps.example.ts.net:8443/"),
            Navigation::External
        );
        assert_eq!(nav("http://vps.example.ts.net/"), Navigation::External);
        assert_eq!(nav("https://github.com/"), Navigation::External);
        assert_eq!(nav("file:///etc/passwd"), Navigation::Block);
        assert_eq!(nav("tauri://localhost/"), Navigation::Block);
        assert_eq!(nav("javascript:alert(1)"), Navigation::Block);
    }

    #[test]
    fn environments_resolve_like_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let none = from_args(&[], dir.path()).unwrap_err();
        assert!(none.to_string().contains("no environment"), "{none}");
        std::fs::write(
            dir.path().join("environments.toml"),
            "default = \"vps\"\n[vps]\nurl = \"wss://vps.example.ts.net\"\n[lan]\nurl = \"http://10.0.0.2:7878\"\n",
        )
        .unwrap();
        let t = from_args(&[], dir.path()).unwrap();
        assert_eq!(t.name, "vps");
        assert_eq!(t.url.as_str(), "https://vps.example.ts.net/");
        assert!(from_args(&["lan".into()], dir.path()).is_err());
        assert!(from_args(&["nope".into()], dir.path()).is_err());
        assert!(from_args(&["local".into()], dir.path()).is_err());
        let t = from_args(&["--url".into(), "http://127.0.0.1:9/".into()], dir.path()).unwrap();
        assert_eq!(t.name, "127.0.0.1");
        assert!(from_args(&["--bogus".into()], dir.path()).is_err());
    }
}

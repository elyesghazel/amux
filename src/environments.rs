//! Named remote environments: `~/.config/perch/environments.toml`.
//!
//! ```toml
//! default = "vps"
//!
//! [vps]
//! url = "https://vps.tail1234.ts.net"
//!
//! [tunnel]
//! url = "ws://127.0.0.1:7878"
//! ```
//!
//! `https://` / `wss://` URLs attach over TLS (e.g. behind `tailscale serve`);
//! plain `http://` / `ws://` is accepted for loopback hosts only. The local daemon (the Unix socket) is the implicit environment `local`. A
//! selected environment that is unknown or unreachable is an error; the client
//! never falls back to another environment or to the local daemon.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::transport::RemoteUrl;

/// The implicit environment that means the local daemon socket.
pub const LOCAL: &str = "local";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    pub url: String,
}

#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Environments {
    #[serde(default)]
    pub default: Option<String>,
    #[serde(flatten)]
    pub envs: BTreeMap<String, Environment>,
}

/// Where an invocation attaches.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    Local,
    Remote { name: String, url: String },
}

pub fn path() -> PathBuf {
    crate::config::config_dir().join("environments.toml")
}

impl Environments {
    pub fn parse(text: &str) -> Result<Self> {
        let envs: Self = toml::from_str(text)?;
        for name in envs.envs.keys() {
            check_name(name)?;
        }
        Ok(envs)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("parsing {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn load() -> Result<Self> {
        Self::load_from(&path())
    }

    /// The environment an invocation attaches to. `explicit` is `-e NAME` or
    /// `perch connect NAME`; without it the file's `default` applies, and
    /// without that the local daemon.
    pub fn resolve(&self, explicit: Option<&str>) -> Result<Target> {
        let (name, how) = match (explicit, self.default.as_deref()) {
            (Some(name), _) => (name, "selected"),
            (None, Some(name)) => (name, "default"),
            (None, None) => return Ok(Target::Local),
        };
        if name == LOCAL {
            return Ok(Target::Local);
        }
        match self.envs.get(name) {
            Some(env) => Ok(Target::Remote {
                name: name.to_owned(),
                url: env.url.clone(),
            }),
            None => {
                let known: Vec<&str> = std::iter::once(LOCAL)
                    .chain(self.envs.keys().map(String::as_str))
                    .collect();
                bail!(
                    "unknown {how} environment '{name}' (known: {}); add it to {} or run perch envs",
                    known.join(", "),
                    path().display()
                )
            }
        }
    }
}

fn check_name(name: &str) -> Result<()> {
    ensure!(
        name != LOCAL,
        "'{LOCAL}' is the built-in local daemon and cannot be redefined"
    );
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c)),
        "invalid environment name '{name}' (use letters, digits, '_' or '-')"
    );
    Ok(())
}

/// Add `[name] url = ...` to the file, keeping its existing text (and
/// comments). An existing entry must already point at the same daemon.
pub fn add(path: &Path, name: &str, url: &str) -> Result<()> {
    check_name(name)?;
    let parsed = RemoteUrl::parse(url)?;
    let envs = Environments::load_from(path)?;
    if let Some(existing) = envs.envs.get(name) {
        ensure!(
            RemoteUrl::parse(&existing.url)? == parsed,
            "environment '{name}' already points at {}; edit {} to change it",
            existing.url,
            path.display()
        );
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let url = toml::Value::String(url.to_owned());
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    write!(file, "\n[{name}]\nurl = {url}\n")?;
    Ok(())
}

/// `perch envs` / `perch env ls`.
pub fn list(args: &[String]) -> Result<()> {
    match args {
        [] => {}
        [ls] if ls == "ls" || ls == "list" => {}
        _ => bail!("usage: perch envs (or perch env ls)"),
    }
    let envs = Environments::load()?;
    let default = envs.default.as_deref().unwrap_or(LOCAL);
    println!("{:<2}{:<16} {:<32} TOKEN", "", "NAME", "URL");
    let mark = |name: &str| if name == default { "*" } else { "" };
    println!(
        "{:<2}{:<16} {:<32} -",
        mark(LOCAL),
        LOCAL,
        "unix socket (perch -L ENV)"
    );
    for (name, env) in &envs.envs {
        let token = match RemoteUrl::parse(&env.url) {
            Ok(url) if crate::pairing::load_token(&url.authority()).is_ok() => "saved",
            Ok(_) => "missing",
            Err(_) => "bad url",
        };
        println!("{:<2}{:<16} {:<32} {token}", mark(name), name, env.url);
    }
    println!("environments: {}", path().display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = r#"
default = "vps"

# the VPS behind tailscale serve
[vps]
url = "ws://127.0.0.1:7878"

[lab]
url = "http://127.0.0.1:7979/"
"#;

    #[test]
    fn parses_entries_and_default() {
        let envs = Environments::parse(FILE).unwrap();
        assert_eq!(envs.default.as_deref(), Some("vps"));
        assert_eq!(envs.envs.len(), 2);
        assert_eq!(envs.envs["vps"].url, "ws://127.0.0.1:7878");
        assert_eq!(envs.envs["lab"].url, "http://127.0.0.1:7979/");
        assert_eq!(Environments::parse("").unwrap(), Environments::default());
    }

    #[test]
    fn rejects_bad_entries() {
        assert!(Environments::parse("[vps]\nurl = 1\n").is_err());
        assert!(Environments::parse("[vps]\nurl = \"ws://a:1\"\ntoken = \"x\"\n").is_err());
        assert!(Environments::parse("[local]\nurl = \"ws://a:1\"\n").is_err());
        assert!(Environments::parse("[\"a b\"]\nurl = \"ws://a:1\"\n").is_err());
    }

    #[test]
    fn default_selection() {
        let envs = Environments::parse(FILE).unwrap();
        let vps = Target::Remote {
            name: "vps".into(),
            url: "ws://127.0.0.1:7878".into(),
        };
        assert_eq!(envs.resolve(None).unwrap(), vps);
        assert_eq!(
            envs.resolve(Some("lab")).unwrap(),
            Target::Remote {
                name: "lab".into(),
                url: "http://127.0.0.1:7979/".into(),
            }
        );
        assert_eq!(envs.resolve(Some(LOCAL)).unwrap(), Target::Local);
        // No file, or no default key: the local daemon.
        assert_eq!(
            Environments::default().resolve(None).unwrap(),
            Target::Local
        );
        let no_default = Environments::parse("[vps]\nurl = \"ws://127.0.0.1:1\"\n").unwrap();
        assert_eq!(no_default.resolve(None).unwrap(), Target::Local);
    }

    #[test]
    fn unknown_environment_errors_without_fallback() {
        let envs = Environments::parse(FILE).unwrap();
        let error = envs.resolve(Some("nope")).unwrap_err().to_string();
        assert!(
            error.contains("unknown selected environment 'nope'"),
            "{error}"
        );
        assert!(error.contains("known: local, lab, vps"), "{error}");
        // A default naming a missing entry is an error too, not the local daemon.
        let broken = Environments::parse("default = \"gone\"\n").unwrap();
        let error = broken.resolve(None).unwrap_err().to_string();
        assert!(
            error.contains("unknown default environment 'gone'"),
            "{error}"
        );
        assert!(Environments::default().resolve(Some("vps")).is_err());
    }

    #[test]
    fn add_appends_and_keeps_existing_text() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environments.toml");
        fs::write(&path, FILE).unwrap();
        add(&path, "pi", "ws://127.0.0.1:7000").unwrap();
        add(&path, "vps", "http://127.0.0.1:7878/").unwrap();
        assert!(add(&path, "vps", "ws://127.0.0.1:9999").is_err());
        add(&path, "ts", "https://box.tail1234.ts.net").unwrap();
        add(&path, "ts", "wss://box.tail1234.ts.net/").unwrap();
        // Same host:port but TLS vs plain: a different daemon.
        assert!(add(&path, "pi", "wss://127.0.0.1:7000").is_err());
        assert!(add(&path, "lan", "ws://192.168.1.5:7878").is_err());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(FILE), "comments survive");
        let envs = Environments::parse(&text).unwrap();
        assert_eq!(envs.envs["pi"].url, "ws://127.0.0.1:7000");
        assert_eq!(envs.envs["ts"].url, "https://box.tail1234.ts.net");
        assert_eq!(envs.envs.len(), 4);
        add(&dir.path().join("new.toml"), "vps", "ws://127.0.0.1:1").unwrap();
    }
}

//! Which daemon the window shows, and which URLs belong to it.
//!
//! The app reads the same `environments.toml` as the `perch` CLI
//! (`$PERCH_CONFIG_DIR` or `~/.config/perch`) and applies the same rule:
//! `https://` / `wss://` to any host, plain `http://` / `ws://` only to a
//! loopback host. The window navigates to that URL, so the web client runs on
//! the daemon's own origin.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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

/// A daemon the window can show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Environment name, or the host for `--url`.
    pub name: String,
    /// Where a window starts (may carry a `#pair=CODE` fragment), or why this
    /// environment can't be opened.
    pub url: Result<Url, String>,
    /// The `default` of environments.toml.
    pub default: bool,
}

/// Every daemon the app knows, and the one it opens with.
#[derive(Debug, PartialEq, Eq)]
pub struct Catalog {
    pub targets: Vec<Target>,
    /// An index into `targets`, or why nothing is opened until one is chosen.
    /// The app never picks another environment by itself.
    pub start: Result<usize, String>,
    /// An explicit pairing URL on the command line can be redeemed at launch.
    pub pair_on_launch: bool,
}

pub const USAGE: &str = "usage: perch-desktop [ENV | --url URL]

  ENV        an environment from environments.toml (default: its `default`)
  --url URL  a daemon URL: https://HOST, or http://127.0.0.1:PORT for a local one;
             a pairing link https://HOST/#pair=CODE pairs this app";

const LOCAL_HELP: &str = "`local` is the daemon's Unix socket, which a window can't open; run \
     `perch serve` with `[server] listen = \"127.0.0.1:PORT\"` and add it as its own environment";

/// Parse the command line (without the program name).
pub fn from_args(args: &[String], config_dir: &Path) -> Result<Catalog> {
    match args {
        [] => {
            let (targets, default) = environments(config_dir)?;
            let start = default_start(&targets, default.as_deref(), config_dir);
            Ok(Catalog {
                targets,
                start,
                pair_on_launch: false,
            })
        }
        [flag, url] if flag == "--url" => {
            let url = parse_url(url)?;
            let pair_on_launch = url.fragment().is_some_and(|part| part.starts_with("pair="));
            let host = url.host_str().unwrap_or("perch").to_string();
            // A broken environments file must not stop an explicit URL.
            let mut targets = environments(config_dir).map(|e| e.0).unwrap_or_else(|e| {
                eprintln!("perch-desktop: {e:#}");
                Vec::new()
            });
            let mut name = host.clone();
            let mut n = 1;
            while targets.iter().any(|t| t.name == name) {
                n += 1;
                name = format!("{host} ({n})");
            }
            targets.insert(
                0,
                Target {
                    name,
                    url: Ok(url),
                    default: false,
                },
            );
            Ok(Catalog {
                targets,
                start: Ok(0),
                pair_on_launch,
            })
        }
        [name] if !name.starts_with('-') => {
            let (targets, _) = environments(config_dir)?;
            if name == "local" {
                bail!("{LOCAL_HELP}");
            }
            let Some(at) = targets.iter().position(|t| &t.name == name) else {
                bail!(
                    "unknown environment `{name}` in {}",
                    file(config_dir).display()
                );
            };
            if let Err(e) = &targets[at].url {
                bail!("environment `{name}`: {e}");
            }
            Ok(Catalog {
                targets,
                start: Ok(at),
                pair_on_launch: false,
            })
        }
        _ => bail!("{USAGE}"),
    }
}

impl Catalog {
    /// The app started itself again after pairing with the daemon on this
    /// computer (#100): the code goes to the start environment, and only if
    /// that is the one it added (`name`) and on loopback. Returns whether it
    /// was used.
    pub fn pair_start_with(&mut self, name: &str, code: &str) -> bool {
        let Ok(at) = self.start else {
            return false;
        };
        let Some(Target {
            name: start,
            url: Ok(url),
            ..
        }) = self.targets.get_mut(at)
        else {
            return false;
        };
        if start != name {
            return false;
        }
        let valid =
            !code.is_empty() && code.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-');
        if !valid || !is_loopback(url) || url.fragment().is_some() {
            return false;
        }
        url.set_fragment(Some(&format!("pair={code}")));
        self.pair_on_launch = true;
        true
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

fn file(config_dir: &Path) -> PathBuf {
    config_dir.join("environments.toml")
}

/// A name as the CLI accepts it; the app also puts it in links and menu ids.
pub fn is_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
}

/// The environments in the file, by name, and its `default`.
fn environments(config_dir: &Path) -> Result<(Vec<Target>, Option<String>)> {
    let path = file(config_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let envs: Environments =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let mut targets = Vec::new();
    for (name, env) in envs.envs {
        ensure!(
            name != "local" && is_env_name(&name),
            "invalid environment name `{}` in {}",
            name.escape_default(),
            path.display()
        );
        targets.push(Target {
            default: envs.default.as_deref() == Some(name.as_str()),
            url: parse_url(&env.url).map_err(|e| format!("{e:#}")),
            name,
        });
    }
    Ok((targets, envs.default))
}

/// What the app opens without an argument: the file's `default` and nothing
/// else.
fn default_start(
    targets: &[Target],
    default: Option<&str>,
    config_dir: &Path,
) -> Result<usize, String> {
    let path = file(config_dir);
    let path = path.display();
    match default {
        None if targets.is_empty() => Err(format!(
            "There are no environments yet. Add one below (it is saved to {path}), \
             or run perch-desktop --url https://HOST."
        )),
        None => Err(format!("There is no `default` in {path}.")),
        Some("local") => Err(format!("The default is `local`: {LOCAL_HELP}.")),
        Some(name) => targets.iter().position(|t| t.name == name).ok_or_else(|| {
            format!(
                "The default `{}` is not an environment in {path}.",
                name.escape_default()
            )
        }),
    }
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

pub fn is_loopback(url: &Url) -> bool {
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

/// Where a URL the page asks for belongs.
#[derive(Debug, PartialEq, Eq)]
pub enum Navigation {
    /// The daemon's own origin: the window may load it.
    Allow,
    /// Another web page: never in the window.
    External,
    /// Anything else (file:, data:, about:, custom schemes): drop it.
    Block,
}

pub fn classify(daemon: &Url, url: &Url) -> Navigation {
    if same_origin(daemon, url) {
        Navigation::Allow
    } else if matches!(url.scheme(), "http" | "https") {
        Navigation::External
    } else {
        Navigation::Block
    }
}

/// Whether the window itself may go to `url`. A refused navigation is only
/// dropped: script can start one at any time, so it never reaches the browser.
pub fn may_navigate(daemon: &Url, url: &Url) -> bool {
    classify(daemon, url) == Navigation::Allow
}

/// At most one link per `gap` goes to the system browser, so a page can't
/// flood it with tabs.
pub struct BrowserLimit {
    gap: Duration,
    last: Cell<Option<Instant>>,
}

impl BrowserLimit {
    pub fn new(gap: Duration) -> Self {
        Self {
            gap,
            last: Cell::new(None),
        }
    }

    /// Whether a new-window request for `url` at `now` opens the system
    /// browser. Only a request that does counts against the limit.
    pub fn opens(&self, daemon: &Url, url: &Url, now: Instant) -> bool {
        let open = classify(daemon, url) != Navigation::Block
            && self
                .last
                .get()
                .is_none_or(|last| now.duration_since(last) >= self.gap);
        if open {
            self.last.set(Some(now));
        }
        open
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
        assert_eq!(nav("about:blank"), Navigation::Block);
    }

    #[test]
    fn the_window_never_leaves_the_daemon_origin() {
        let daemon = url("https://vps.example.ts.net/");
        let may = |s| may_navigate(&daemon, &url(s));
        assert!(may("https://vps.example.ts.net/#pair=X"));
        assert!(!may("https://github.com/"));
        assert!(!may("about:blank"));
        assert!(!may("data:text/html,x"));
    }

    #[test]
    fn new_windows_reach_the_browser_at_most_once_a_second() {
        let daemon = url("https://vps.example.ts.net/");
        let link = url("https://github.com/");
        let limit = BrowserLimit::new(Duration::from_secs(1));
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        // Blocked URLs open nothing and don't use up the slot.
        assert!(!limit.opens(&daemon, &url("about:blank"), at(0)));
        assert!(!limit.opens(&daemon, &url("file:///etc/passwd"), at(0)));
        assert!(limit.opens(&daemon, &link, at(0)));
        assert!(!limit.opens(&daemon, &link, at(1)));
        assert!(!limit.opens(&daemon, &daemon, at(999)));
        // Refused requests don't push the next slot back.
        assert!(limit.opens(&daemon, &link, at(1000)));
        assert!(!limit.opens(&daemon, &link, at(1999)));
        assert!(limit.opens(&daemon, &link, at(2000)));
    }

    fn names(catalog: &Catalog) -> Vec<&str> {
        catalog.targets.iter().map(|t| t.name.as_str()).collect()
    }

    fn write(dir: &Path, text: &str) {
        std::fs::write(dir.join("environments.toml"), text).unwrap();
    }

    #[test]
    fn environments_resolve_like_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let empty = from_args(&[], dir.path()).unwrap();
        assert!(empty.targets.is_empty());
        assert!(empty.start.unwrap_err().contains("no environments"));
        write(
            dir.path(),
            "default = \"vps\"\n[vps]\nurl = \"wss://vps.example.ts.net\"\n[lan]\nurl = \"http://10.0.0.2:7878\"\n",
        );
        let c = from_args(&[], dir.path()).unwrap();
        assert_eq!(names(&c), ["lan", "vps"]);
        assert_eq!(c.start, Ok(1));
        assert!(c.targets[1].default && !c.targets[0].default);
        assert_eq!(
            c.targets[1].url.as_ref().unwrap().as_str(),
            "https://vps.example.ts.net/"
        );
        // A bad entry is listed with its reason and can't be started with.
        assert!(
            c.targets[0]
                .url
                .as_ref()
                .unwrap_err()
                .contains("plain http")
        );
        assert!(from_args(&["lan".into()], dir.path()).is_err());
        assert!(from_args(&["nope".into()], dir.path()).is_err());
        assert!(from_args(&["local".into()], dir.path()).is_err());
        assert!(from_args(&["--bogus".into()], dir.path()).is_err());
    }

    #[test]
    fn without_a_usable_default_nothing_is_picked() {
        let dir = tempfile::tempdir().unwrap();
        let local = "[box]\nurl = \"http://127.0.0.1:7878\"\n";
        for (default, why) in [
            ("", "no `default`"),
            ("default = \"gone\"\n", "not an environment"),
            ("default = \"local\"\n", "Unix socket"),
        ] {
            write(dir.path(), &format!("{default}{local}"));
            let c = from_args(&[], dir.path()).unwrap();
            assert_eq!(names(&c), ["box"]);
            let e = c.start.unwrap_err();
            assert!(e.contains(why), "{e}");
        }
    }

    #[test]
    fn an_explicit_url_joins_the_list_under_its_own_name() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "default = \"localhost\"\n[localhost]\nurl = \"http://localhost:1\"\n",
        );
        let args = ["--url".into(), "http://localhost:9/#pair=X".into()];
        let c = from_args(&args, dir.path()).unwrap();
        assert_eq!(names(&c), ["localhost (2)", "localhost"]);
        assert_eq!(c.start, Ok(0));
        write(dir.path(), "not toml [");
        let c = from_args(&args, dir.path()).unwrap();
        assert_eq!(names(&c), ["localhost"]);
        assert!(from_args(&[], dir.path()).is_err());
    }

    #[test]
    fn only_a_pairing_url_given_on_the_command_line_can_auto_pair() {
        let dir = tempfile::tempdir().unwrap();
        let pairing = "http://localhost:9/#pair=ABCD-EFGH";
        write(
            dir.path(),
            &format!("default = \"box\"\n[box]\nurl = \"{pairing}\"\n"),
        );
        assert!(!from_args(&[], dir.path()).unwrap().pair_on_launch);
        assert!(
            !from_args(&["box".into()], dir.path())
                .unwrap()
                .pair_on_launch
        );
        assert!(
            !from_args(&["--url".into(), "http://localhost:9/".into()], dir.path())
                .unwrap()
                .pair_on_launch
        );
        assert!(
            from_args(&["--url".into(), pairing.into()], dir.path())
                .unwrap()
                .pair_on_launch
        );
    }

    #[test]
    fn a_relaunch_code_pairs_only_a_loopback_start() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "default = \"pc\"\n[pc]\nurl = \"http://127.0.0.1:7878\"\n[vps]\nurl = \"https://vps.example.net\"\n",
        );
        let mut c = from_args(&[], dir.path()).unwrap();
        assert!(!c.pair_start_with("pc", "AB#CD"));
        assert!(!c.pair_start_with("pc", ""));
        assert!(!c.pair_start_with("other", "ABCD-EFGH"));
        assert!(!c.pair_on_launch);
        assert!(c.pair_start_with("pc", "ABCD-EFGH"));
        assert!(c.pair_on_launch);
        assert_eq!(
            c.targets[0].url.as_ref().unwrap().as_str(),
            "http://127.0.0.1:7878/#pair=ABCD-EFGH"
        );
        write(
            dir.path(),
            "default = \"vps\"\n[vps]\nurl = \"https://vps.example.net\"\n",
        );
        let mut c = from_args(&[], dir.path()).unwrap();
        assert!(!c.pair_start_with("vps", "ABCD-EFGH"));
        assert!(!c.pair_on_launch);
        write(dir.path(), "");
        let mut c = from_args(&[], dir.path()).unwrap();
        assert!(!c.pair_start_with("pc", "ABCD-EFGH"));
    }

    #[test]
    fn names_follow_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["\"a b\"", "\"<x>\"", "\"a/b\"", "local"] {
            write(dir.path(), &format!("[{bad}]\nurl = \"https://h\"\n"));
            assert!(from_args(&[], dir.path()).is_err(), "{bad}");
        }
    }
}

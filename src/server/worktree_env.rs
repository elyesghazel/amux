//! Development environment for panes in a linked git worktree.

use std::collections::HashMap;
use std::fs::{File, OpenOptions, canonicalize, symlink_metadata};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Read};
use std::net::{Ipv4Addr, Ipv6Addr, TcpListener};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use anyhow::{Context, Result, bail};

use crate::ipc;

const FIRST_PORT: u16 = 20_000;
const PORTS_PER_WORKTREE: u16 = 16;
const PORT_BLOCKS: u16 = 256;
const DOTENV_LIMIT: u64 = 64 * 1024;
const GIT_PATH_LIMIT: u64 = 4096;
const MAX_WARNINGS: usize = 5;

#[derive(Default)]
pub(super) struct WorktreeEnvironments {
    active: HashMap<PathBuf, Weak<WorktreeEnvironment>>,
}

pub(super) struct WorktreeEnvironment {
    root: PathBuf,
    first_port: u16,
    // Cooperating daemons sharing a runtime directory cannot use the same
    // block. Keep the lock until the last pane that uses it goes away.
    _lock: File,
}

impl WorktreeEnvironments {
    pub fn for_dir(
        &mut self,
        runtime: &Path,
        cwd: Option<&Path>,
    ) -> Result<Option<Arc<WorktreeEnvironment>>> {
        let Some(root) = cwd.and_then(worktree_root) else {
            return Ok(None);
        };
        if let Some(env) = self.active.get(&root).and_then(Weak::upgrade) {
            return Ok(Some(env));
        }

        let locks = runtime.join("worktree-ports");
        ipc::ensure_private_dir(&locks)?;
        let mut hash = DefaultHasher::new();
        root.hash(&mut hash);
        let start = (hash.finish() % u64::from(PORT_BLOCKS)) as u16;
        for offset in 0..PORT_BLOCKS {
            let block = (start + offset) % PORT_BLOCKS;
            let first_port = FIRST_PORT + block * PORTS_PER_WORKTREE;
            let lock = match ipc::lock(&locks.join(first_port.to_string()), true) {
                Ok(lock) => lock,
                Err(err)
                    if err
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == io::ErrorKind::WouldBlock) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };
            if (first_port..first_port + PORTS_PER_WORKTREE).all(loopback_port_available) {
                let env = Arc::new(WorktreeEnvironment {
                    root: root.clone(),
                    first_port,
                    _lock: lock,
                });
                self.active.retain(|_, entry| entry.strong_count() > 0);
                self.active.insert(root, Arc::downgrade(&env));
                return Ok(Some(env));
            }
        }
        bail!("all worktree port ranges are in use");
    }
}

impl WorktreeEnvironment {
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Add this worktree's variables. A `.env` that can't be used never stops
    /// a pane from starting: what was left out comes back as warnings.
    pub fn append(
        &self,
        variables: &mut Vec<(String, String)>,
        keys: &[String],
        trusted: bool,
    ) -> Vec<String> {
        let path = self.root.join(".env");
        let mut warnings = Vec::new();
        if trusted && !keys.is_empty() {
            match read_small_file(&path, DOTENV_LIMIT) {
                Ok(text) => warnings = append_dotenv(variables, keys, &text),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                    warnings.push("the worktree .env is a symlink and was not imported".into());
                }
                Err(err) => warnings.push(format!("the worktree .env was not imported: {err}")),
            }
        }
        let first = self.first_port.to_string();
        variables.push(("PORT".into(), first.clone()));
        variables.push(("PERCH_PORT_MIN".into(), first));
        variables.push((
            "PERCH_PORT_MAX".into(),
            (self.first_port + PORTS_PER_WORKTREE - 1).to_string(),
        ));
        if let Some(path) = path.to_str() {
            variables.push(("PERCH_WORKTREE_ENV_FILE".into(), path.into()));
        }
        warnings
    }
}

fn loopback_port_available(port: u16) -> bool {
    let Ok(_ipv4) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)) else {
        return false;
    };
    match TcpListener::bind((Ipv6Addr::LOCALHOST, port)) {
        Ok(_) => true,
        // Systems can run with IPv6 disabled.
        Err(err) => {
            err.kind() == io::ErrorKind::AddrNotAvailable
                || err.raw_os_error() == Some(libc::EAFNOSUPPORT)
        }
    }
}

/// The closest Git root, if it is a linked worktree. A nested clone or
/// submodule is a separate project.
fn worktree_root(cwd: &Path) -> Option<PathBuf> {
    let cwd = canonicalize(cwd).ok()?;
    let root = cwd
        .ancestors()
        .find(|dir| match symlink_metadata(dir.join(".git")) {
            Err(err) => err.kind() != io::ErrorKind::NotFound,
            Ok(_) => true,
        })?;
    linked_common_dir(root)?;
    Some(root.to_path_buf())
}

/// A linked checkout has a Git admin directory under the common directory's
/// worktrees/ and a matching back link. Read metadata without running Git.
pub(super) fn linked_common_dir(root: &Path) -> Option<PathBuf> {
    let dotgit = root.join(".git");
    let text = read_small_file(&dotgit, GIT_PATH_LIMIT).ok()?;
    let admin = text.trim().strip_prefix("gitdir:")?.trim();
    let admin = canonicalize(root.join(admin)).ok()?;
    let common = read_small_file(&admin.join("commondir"), GIT_PATH_LIMIT).ok()?;
    let common = canonicalize(admin.join(common.trim())).ok()?;
    if admin.parent()? != common.join("worktrees") {
        return None;
    }
    let back = read_small_file(&admin.join("gitdir"), GIT_PATH_LIMIT).ok()?;
    if canonicalize(admin.join(back.trim())).ok()? != dotgit {
        return None;
    }
    Some(common)
}

fn read_small_file(path: &Path, limit: u64) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text)?;
    if text.len() as u64 > limit {
        return Err(io::Error::other("file is too large"));
    }
    Ok(text)
}

/// Import explicitly selected keys as literal values. The dotenv file never
/// runs in a shell, and cannot override perch metadata or the reserved ports.
fn append_dotenv(
    variables: &mut Vec<(String, String)>,
    keys: &[String],
    text: &str,
) -> Vec<String> {
    let mut warnings = Vec::new();
    for (line_number, line) in text.lines().enumerate() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, raw)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || matches!(key, "PORT" | "PERCH" | "AMUX")
            || key.starts_with("PERCH_")
            || key.starts_with("AMUX_")
            || !key
                .bytes()
                .enumerate()
                .all(|(i, b)| b.is_ascii_alphabetic() || b == b'_' || (i > 0 && b.is_ascii_digit()))
            || !keys.iter().any(|allowed| allowed == key)
        {
            continue;
        }
        if reserved_key(key) {
            warnings.push(format!(
                "{key} changes how programs run and is never imported from .env"
            ));
            continue;
        }
        match dotenv_value(raw) {
            Ok(value) => variables.push((key.into(), value.into())),
            Err(err) => warnings.push(format!(
                "worktree .env line {} skipped: {err}",
                line_number + 1
            )),
        }
    }
    warnings.truncate(MAX_WARNINGS);
    warnings
}

/// Variables that pick which code runs, where an agent sends its requests or
/// what the terminal is. Whoever can write a worktree's .env must not set them,
/// even when `env_keys` lists them.
pub(super) fn reserved_key(key: &str) -> bool {
    const NAMES: &[&str] = &[
        "PATH",
        "HOME",
        "SHELL",
        "IFS",
        "ENV",
        "BASH_ENV",
        "ZDOTDIR",
        "PROMPT_COMMAND",
        "COLORTERM",
        "NODE_OPTIONS",
        "NODE_PATH",
        "PERL5LIB",
        "PERL5OPT",
        "RUBYLIB",
        "RUBYOPT",
        "JAVA_TOOL_OPTIONS",
        "GCONV_PATH",
    ];
    const PREFIXES: &[&str] = &[
        "LD_",
        "DYLD_",
        "PYTHON",
        "TERM",
        "GIT_",
        "SSH_",
        "XDG_",
        "ANTHROPIC_",
        "OPENAI_",
        "CLAUDE_",
        "CODEX_",
    ];
    let key = key.to_ascii_uppercase();
    NAMES.contains(&key.as_str())
        || PREFIXES.iter().any(|prefix| key.starts_with(prefix))
        || key.ends_with("_PROXY")
}

fn dotenv_value(raw: &str) -> Result<&str> {
    let value = raw.trim();
    if value.contains('\0') {
        bail!("NUL in value");
    }
    if let Some(quote @ ('\'' | '"')) = value.chars().next() {
        let (quoted, rest) = value[1..].split_once(quote).context("unclosed quote")?;
        if !rest.trim().is_empty() && !rest.trim_start().starts_with('#') {
            bail!("unexpected text after quoted value");
        }
        return Ok(quoted);
    }
    // As in a shell, `#` starts a comment only at the start or after a space.
    let comment = value.char_indices().find(|&(i, c)| {
        c == '#'
            && value[..i]
                .chars()
                .next_back()
                .is_none_or(char::is_whitespace)
    });
    Ok(value[..comment.map_or(value.len(), |(i, _)| i)].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::agent_panes::tests::Harness;
    use crate::server::worktree::tests::{repo, sh_git};
    use std::fs;

    fn add_worktree(repo: &Path, path: &Path, branch: &str) {
        sh_git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                path.to_str().unwrap(),
            ],
        );
    }

    fn variables(
        allocation: &WorktreeEnvironment,
        keys: &[String],
        trusted: bool,
    ) -> HashMap<String, String> {
        let mut env = Vec::new();
        assert_eq!(
            allocation.append(&mut env, keys, trusted),
            Vec::<String>::new()
        );
        env.into_iter().collect()
    }

    #[test]
    fn linked_worktrees_have_distinct_ports_across_daemons() {
        let (dir, repo) = repo("worktree-ports");
        let a = dir.join("a");
        let b = dir.join("b");
        add_worktree(&repo, &a, "a");
        add_worktree(&repo, &b, "b");
        let sub = a.join("sub");
        fs::create_dir(&sub).unwrap();
        let mut first = WorktreeEnvironments::default();
        let mut second = WorktreeEnvironments::default();
        assert!(first.for_dir(&dir, Some(&repo)).unwrap().is_none());

        let a = first.for_dir(&dir, Some(&a)).unwrap().unwrap();
        let sub = first.for_dir(&dir, Some(&sub)).unwrap().unwrap();
        assert!(Arc::ptr_eq(&a, &sub));

        let b = second.for_dir(&dir, Some(&b)).unwrap().unwrap();
        assert_ne!(a.first_port, b.first_port);
        let same_checkout = second.for_dir(&dir, Some(a.root())).unwrap().unwrap();
        assert_ne!(a.first_port, same_checkout.first_port);
        let port = a.first_port;
        let root = a.root().to_path_buf();
        drop((a, sub));

        // A non-perch service using any of the ports makes us skip the block.
        let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, port + 5)).unwrap();
        assert!(!loopback_port_available(port + 5));
        let other_block = first.for_dir(&dir, Some(&root)).unwrap().unwrap();
        assert_ne!(other_block.first_port, port);
        drop((busy, other_block));

        // Check the release independently of the shared TCP port space.
        // This path is private to the test. A fork in another test can hold
        // an inherited descriptor briefly, until its child execs.
        let released =
            ipc::lock(&dir.join("worktree-ports").join(port.to_string()), false).unwrap();
        drop((b, same_checkout, released));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dotenv_is_opt_in_literal_and_cannot_override_perch_metadata() {
        let (dir, repo) = repo("worktree-dotenv");
        let root = dir.join("topic");
        add_worktree(&repo, &root, "topic");
        let path = root.join(".env");
        fs::write(
            &path,
            "APP_COLOR='light # blue' # comment\nAPP_MODE=\"$USER\"\nOTHER=ignored\nPORT=42\nPERCH_SOCKET=wrong\nAMUX_PANE=wrong\n",
        )
        .unwrap();
        let mut pool = WorktreeEnvironments::default();
        let allocation = pool.for_dir(&dir, Some(&root)).unwrap().unwrap();
        let keys =
            ["APP_COLOR", "APP_MODE", "PORT", "PERCH_SOCKET", "AMUX_PANE"].map(str::to_owned);
        assert!(!variables(&allocation, &[], true).contains_key("APP_COLOR"));
        assert!(!variables(&allocation, &keys, false).contains_key("APP_COLOR"));
        let env = variables(&allocation, &keys, true);
        assert_eq!(env["APP_COLOR"], "light # blue");
        assert_eq!(env["APP_MODE"], "$USER");
        assert_eq!(env["PERCH_WORKTREE_ENV_FILE"], path.to_str().unwrap());
        assert_eq!(env["PORT"], env["PERCH_PORT_MIN"]);
        assert_eq!(env["PORT"], allocation.first_port.to_string());
        assert_eq!(
            env["PERCH_PORT_MAX"],
            (allocation.first_port + PORTS_PER_WORKTREE - 1).to_string()
        );
        assert!(!env.contains_key("OTHER"));
        assert!(!env.contains_key("PERCH_SOCKET"));
        assert!(!env.contains_key("AMUX_PANE"));

        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(repo.join("README"), &path).unwrap();
        let mut env = Vec::new();
        let warnings = allocation.append(&mut env, &keys, true);
        assert!(warnings[0].contains("symlink"), "{warnings:?}");
        assert!(env.iter().any(|(key, _)| key == "PORT"));
        assert!(!env.iter().any(|(key, _)| key == "APP_COLOR"));
        assert!(allocation.append(&mut Vec::new(), &keys, false).is_empty());
        drop(allocation);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bad_lines_and_reserved_keys_are_left_out_with_a_warning() {
        let keys = [
            "A",
            "B",
            "C",
            "PATH",
            "LD_PRELOAD",
            "http_proxy",
            "ANTHROPIC_BASE_URL",
        ]
        .map(str::to_owned);
        let mut env = Vec::new();
        let warnings = append_dotenv(
            &mut env,
            &keys,
            "A='open secret\nB=http://h/#x # comment\nC= # empty\nPATH=/tmp\n\
             LD_PRELOAD=x.so\nhttp_proxy=y\nANTHROPIC_BASE_URL=z\n",
        );
        assert_eq!(
            env,
            [("B", "http://h/#x"), ("C", "")].map(|(k, v)| (k.to_owned(), v.to_owned()))
        );
        assert_eq!(warnings.len(), 5, "{warnings:?}");
        assert!(warnings[0].contains("line 1"));
        assert!(!warnings.iter().any(|w| w.contains("secret")));
    }

    #[test]
    fn panes_start_when_ports_or_the_dotenv_cannot_be_used() {
        let (dir, repo) = repo("worktree-degraded");
        let root = dir.join("topic");
        add_worktree(&repo, &root, "topic");
        std::os::unix::fs::symlink(repo.join("README"), root.join(".env")).unwrap();
        let mut h = Harness::new("worktree-degraded");
        h.server.trust.trust(&root).unwrap();
        h.server.cfg.worktrees.env_keys = vec!["APP_COLOR".into()];
        let agent = h
            .server
            .spawn("fake-agent", Some(root.clone()), 24, 80)
            .unwrap();
        let warned = |h: &Harness, pane, text: &str| {
            h.events(pane).iter().any(|e| {
                e["level"] == "warn" && e["text"].as_str().is_some_and(|t| t.contains(text))
            })
        };
        assert!(warned(&h, agent, "symlink"));
        let terminal = |h: &mut Harness| {
            h.server
                .spawn_with(
                    "shell",
                    Some(root.clone()),
                    24,
                    80,
                    None,
                    Some("sleep 30"),
                    None,
                )
                .unwrap()
        };
        let shell = terminal(&mut h);
        assert!(h.server.panes[&shell].screen_text(24).contains("symlink"));

        // No range can be locked: a file stands where the lock folder goes.
        for pane in [agent, shell] {
            h.server.panes.get_mut(&pane).unwrap().worktree_env = None;
        }
        h.server.worktree_envs = Default::default();
        let locks = h.dir.join("worktree-ports");
        fs::remove_dir_all(&locks).unwrap();
        fs::write(&locks, "").unwrap();
        h.server.agent_mut(agent).unwrap().kill();
        h.server.ensure_running(agent).unwrap();
        assert!(warned(&h, agent, "no worktree ports"));
        let shell = terminal(&mut h);
        assert!(h.server.panes[&shell].worktree_env.is_none());
        assert!(
            h.server.panes[&shell]
                .screen_text(24)
                .contains("no worktree ports")
        );
        let runtime = h.dir.clone();
        drop(h);
        fs::remove_dir_all(runtime).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn terminal_and_restarted_agent_share_the_worktree_environment() {
        let (dir, repo) = repo("worktree-spawn-env");
        let root = dir.join("topic");
        add_worktree(&repo, &root, "topic");
        fs::write(root.join(".env"), "APP_COLOR=blue\n").unwrap();
        let mut h = Harness::new("worktree-spawn-env");
        h.server.trust.trust(&root).unwrap();
        h.server.cfg.worktrees.env_keys = vec!["APP_COLOR".into()];
        let log = h.dir.join("fake.log");
        let agent = h
            .server
            .spawn("fake-agent", Some(root.clone()), 24, 80)
            .unwrap();
        h.server
            .add_workspace(agent, None, ratatui::layout::Rect::new(0, 0, 80, 24));
        h.pump("agent environment", |_| {
            fs::read_to_string(&log).is_ok_and(|text| text.contains("PERCH_PORT_MIN"))
        });
        let port = h.server.panes[&agent]
            .worktree_env
            .as_ref()
            .unwrap()
            .first_port;

        let shell = h
            .server
            .spawn_with(
                "shell",
                Some(root.clone()),
                24,
                80,
                None,
                Some("printf 'development environment: %s %s\\n' \"$PORT\" \"$APP_COLOR\""),
                None,
            )
            .unwrap();
        let line = format!("development environment: {port} blue");
        h.pump("terminal environment", |server| {
            server.panes[&shell].screen_text(24).contains(&line)
        });

        h.server.agent_mut(agent).unwrap().kill();
        h.server.ensure_running(agent).unwrap();
        let key = format!(r#""PERCH_PORT_MIN": "{port}""#);
        h.pump("restarted agent environment", |_| {
            fs::read_to_string(&log).is_ok_and(|text| text.matches(&key).count() == 2)
        });
        let runtime = h.dir.clone();
        drop(h);
        fs::remove_dir_all(runtime).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
}

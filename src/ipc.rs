//! Control socket. `perch notify`, agent hooks, `perch spawn/ls/read/...` and the
//! `perch mcp` tool server all talk to the running perch through it. Its path is
//! exported to every pane as PERCH_SOCKET, the pane's id as PERCH_PANE and its
//! secret as PERCH_PANE_TOKEN (sent along with every `from` claim).
//!
//! One JSON request per connection, one JSON reply line back.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

pub use crate::proto::{NotifyMsg, PaneToken, Request, SpawnReq};

static ENV_OVERRIDE: OnceLock<String> = OnceLock::new();
const START_TIMEOUT: Duration = Duration::from_secs(2);

pub fn select_env(env: String) -> Result<()> {
    validate_env(&env)?;
    ENV_OVERRIDE
        .set(env)
        .expect("one environment per invocation");
    Ok(())
}

pub fn selected_env() -> Result<String> {
    let env = ENV_OVERRIDE
        .get()
        .cloned()
        .or_else(|| crate::compat::env_var("ENV"))
        .unwrap_or_else(|| "default".into());
    validate_env(&env)?;
    Ok(env)
}

pub fn validate_env(env: &str) -> Result<()> {
    ensure!(
        !env.is_empty()
            && !matches!(env, "." | "..")
            && env
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
        "invalid environment name '{env}' (use letters, digits, '.', '_' or '-')"
    );
    Ok(())
}

pub fn socket_path(env: &str) -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join("perch"))
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/perch-{}", uid())));
    dir.join(format!("{env}.sock"))
}

pub fn uid() -> libc::uid_t {
    // getuid takes no arguments and cannot fail.
    unsafe { libc::getuid() }
}

pub fn ensure_socket_dir(path: &Path) -> Result<()> {
    ensure_private_dir(path.parent().context("missing socket directory")?)
}

/// Create `dir` (and missing parents) as 0700, or tighten an existing one to
/// 0700. It must be a real directory, not a symlink, owned by this user.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == uid(),
        "not a directory owned by this user: {}",
        dir.display()
    );
    if meta.mode() & 0o7777 != 0o700 {
        fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn lock(path: &Path, nonblocking: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    let flags = libc::LOCK_EX | if nonblocking { libc::LOCK_NB } else { 0 };
    loop {
        // The lock is held for the lifetime of this file descriptor.
        if unsafe { libc::flock(file.as_raw_fd(), flags) } == 0 {
            return Ok(file);
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error).with_context(|| format!("locking {}", path.display()));
        }
    }
}

pub fn daemon_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn connect(path: &Path) -> Result<Option<UnixStream>> {
    match UnixStream::connect(path) {
        Ok(stream) => Ok(Some(stream)),
        Err(error) if daemon_missing(&error) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("connecting {}", path.display())),
    }
}

/// `$XDG_STATE_HOME/perch`, or ~/.local/state/perch.
pub fn state_dir() -> Result<PathBuf> {
    Ok(dirs::state_dir()
        .or_else(|| dirs::home_dir().map(|dir| dir.join(".local/state")))
        .context("cannot find the perch state directory")?
        .join("perch"))
}

/// The state dir, created or tightened to 0700: it holds device tokens, the
/// paired-device store and daemon logs.
pub fn private_state_dir() -> Result<PathBuf> {
    let dir = state_dir()?;
    ensure_private_dir(&dir)?;
    Ok(dir)
}

/// Open a daemon log for appending, created 0600 or tightened to 0600.
fn open_log(path: &Path) -> Result<File> {
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    if log.metadata()?.mode() & 0o7777 != 0o600 {
        log.set_permissions(Permissions::from_mode(0o600))?;
    }
    Ok(log)
}

pub fn connect_or_start(env: &str) -> Result<UnixStream> {
    let path = socket_path(env);
    if let Some(stream) = connect(&path)? {
        return Ok(stream);
    }
    ensure_socket_dir(&path)?;
    let _start_lock = lock(&path.with_extension("lock"), false)?;
    if let Some(stream) = connect(&path)? {
        return Ok(stream);
    }

    let log_path = private_state_dir()?.join(format!("{env}.log"));
    let log = open_log(&log_path)?;

    let mut child = Command::new(std::env::current_exe()?);
    // An auto-started daemon never opens the TCP listener, even if configured.
    child.args(["serve", "--env", env, "--local"]);
    for name in ["SOCKET", "PANE", "PANE_TOKEN", "PARENT"] {
        for var in crate::compat::env_names(name) {
            child.env_remove(var);
        }
    }
    child
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // setsid is async-signal-safe and leaves the daemon without a controlling terminal.
    unsafe {
        child.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = child.spawn().context("starting perch serve")?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(stream) = connect(&path)? {
            // Reap the daemon if it exits while this TUI is still running.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(stream);
        }
        // A foreground `serve` can win the lifetime lock while our child
        // starts. Give that listener the same readiness window.
        if Instant::now() >= deadline {
            let _ = child.try_wait();
            bail!("perch serve did not start (see {})", log_path.display());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn request_path() -> Result<PathBuf> {
    if ENV_OVERRIDE.get().is_none()
        && let Some(path) = crate::compat::env_var_os("SOCKET")
    {
        return Ok(PathBuf::from(path));
    }
    Ok(socket_path(&selected_env()?))
}

/// Send a request to the pane's daemon or the selected environment.
pub fn request(req: &Request) -> Result<Value> {
    request_at(&request_path()?, req)
}

pub fn request_at(path: &Path, req: &Request) -> Result<Value> {
    let v = reply_at(path, req)?;
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        bail!(
            "{}",
            v.get("error")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
        );
    }
    Ok(v)
}

/// The daemon's reply to `req`, `{ok:false, ...}` included.
pub fn reply(req: &Request) -> Result<Value> {
    reply_at(&request_path()?, req)
}

fn reply_at(path: &Path, req: &Request) -> Result<Value> {
    let mut s =
        UnixStream::connect(path).with_context(|| format!("connecting {}", path.display()))?;
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply)?;
    let reply = reply.trim();
    if reply == "ok" {
        return Ok(json!({"ok": true}));
    }
    serde_json::from_str(reply).with_context(|| format!("bad reply: {reply}"))
}

/// Ring a pane. Sent as a bare message (no "op"), which every perch version
/// understands, so hooks keep working in sessions started with an older binary.
pub fn send(msg: &NotifyMsg) -> Result<()> {
    let path = request_path()?;
    let mut s =
        UnixStream::connect(&path).with_context(|| format!("connecting {}", path.display()))?;
    s.write_all(format!("{}\n", serde_json::to_string(msg)?).as_bytes())?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply)?;
    match reply.trim() {
        "ok" => Ok(()),
        r => match serde_json::from_str::<Value>(r) {
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => Ok(()),
            _ => bail!("{r}"),
        },
    }
}

/// This process's pane, if it runs inside perch.
pub fn own_pane() -> Option<u32> {
    if let Some(env) = ENV_OVERRIDE.get()
        && crate::compat::env_var_os("SOCKET").as_deref() != Some(socket_path(env).as_os_str())
    {
        return None;
    }
    crate::compat::env_var("PANE").and_then(|p| p.parse().ok())
}

/// The token proving [`own_pane`] to the daemon (PERCH_PANE_TOKEN).
pub fn own_token() -> Option<PaneToken> {
    own_pane()?;
    crate::compat::env_var("PANE_TOKEN").map(PaneToken::new)
}

/// `perch notify --hook`: map a Claude Code hook payload (JSON on stdin) to a ring.
/// Always exits quietly outside perch, so a globally installed hook is harmless.
pub fn notify_from_hook() -> Result<()> {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    if crate::compat::env_var("SOCKET").is_none() {
        return Ok(());
    }
    let v: serde_json::Value = serde_json::from_str(&input).unwrap_or(serde_json::Value::Null);
    let event = v
        .get("hook_event_name")
        .and_then(|e| e.as_str())
        .unwrap_or("");
    let text = |k: &str| v.get(k).and_then(|m| m.as_str()).map(str::to_string);
    let mut reply = None;
    let (kind, message) = match event {
        "Notification" => (
            "attention",
            text("message").or(Some("needs your input".into())),
        ),
        "Stop" => {
            reply = text("last_assistant_message")
                .or_else(|| text("transcript_path").and_then(|p| last_reply(Path::new(&p))));
            let first = reply
                .as_deref()
                .and_then(|r| r.lines().find(|l| !l.trim().is_empty()))
                .map(|l| l.trim().to_string());
            ("done", first.or(Some("finished".to_string())))
        }
        "UserPromptSubmit" | "PostToolUse" => ("working", None),
        "SessionEnd" => ("clear", None),
        _ => return Ok(()),
    };
    let _ = send(&NotifyMsg {
        pane: own_pane(),
        kind: kind.into(),
        title: text("title"),
        message,
        hook: true,
        reply,
        token: own_token(),
    });
    Ok(())
}

/// Text of the last assistant message in a Claude Code transcript (JSONL).
fn last_reply(path: &Path) -> Option<String> {
    let data = std::fs::read_to_string(path).ok()?;
    for line in data.lines().rev() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let content = v.pointer("/message/content")?;
        let text: Vec<&str> = match content {
            Value::String(s) => vec![s.as_str()],
            Value::Array(parts) => parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect(),
            _ => vec![],
        };
        if !text.is_empty() {
            let mut out = text.join("\n");
            if out.len() > 20_000 {
                let mut cut = 20_000;
                while !out.is_char_boundary(cut) {
                    cut -= 1;
                }
                out.truncate(cut);
                out.push_str("\n[…truncated]");
            }
            return Some(out);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn private_dir_is_created_0700_and_an_existing_0755_one_tightened() {
        let root = tempfile::tempdir().unwrap();
        let fresh = root.path().join("state/perch");
        ensure_private_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);

        let loose = root.path().join("loose");
        fs::create_dir(&loose).unwrap();
        fs::set_permissions(&loose, Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&loose).unwrap();
        assert_eq!(mode(&loose), 0o700);

        let link = root.path().join("link");
        std::os::unix::fs::symlink(&loose, &link).unwrap();
        assert!(ensure_private_dir(&link).is_err(), "a symlink is refused");
    }

    #[test]
    fn daemon_log_is_created_0600_and_an_existing_0644_one_tightened() {
        let root = tempfile::tempdir().unwrap();
        let fresh = root.path().join("pc.log");
        open_log(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o600);

        let loose = root.path().join("old.log");
        fs::write(&loose, "kept\n").unwrap();
        fs::set_permissions(&loose, Permissions::from_mode(0o644)).unwrap();
        writeln!(open_log(&loose).unwrap(), "appended").unwrap();
        assert_eq!(mode(&loose), 0o600);
        assert_eq!(fs::read_to_string(&loose).unwrap(), "kept\nappended\n");
    }
}

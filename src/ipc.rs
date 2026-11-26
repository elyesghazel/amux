//! Control socket: `amux notify` (and agent hooks) talk to the running amux
//! through it. Path is exported to every pane as AMUX_SOCKET.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::event::AppEvent;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifyMsg {
    pub pane: Option<u32>,
    /// "attention" | "done" | "working" | "clear"
    pub kind: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    /// Sent by an agent hook (switches the pane off heuristics).
    #[serde(default)]
    pub hook: bool,
}

pub fn socket_path() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join(format!("amux-{}", unsafe { libc::getuid() })));
    base.join("amux").join(format!("{}.sock", std::process::id()))
}

pub fn listen(path: &Path, tx: Sender<AppEvent>) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    let reply = match serde_json::from_str::<NotifyMsg>(&line) {
                        Ok(msg) => {
                            let _ = tx.send(AppEvent::Notify(msg));
                            "ok\n".to_string()
                        }
                        Err(e) => format!("error: {e}\n"),
                    };
                    let _ = (&stream).write_all(reply.as_bytes());
                }
            });
        }
    });
    Ok(())
}

pub fn send(msg: &NotifyMsg) -> Result<()> {
    let path = std::env::var("AMUX_SOCKET").context("not inside amux (AMUX_SOCKET unset)")?;
    let mut s = UnixStream::connect(&path).with_context(|| format!("connecting {path}"))?;
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply)?;
    if reply.trim() != "ok" {
        bail!("{}", reply.trim());
    }
    Ok(())
}

/// `amux notify --hook`: map a Claude Code hook payload (JSON on stdin) to a ring.
/// Always exits quietly outside amux, so a globally installed hook is harmless.
pub fn notify_from_hook() -> Result<()> {
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    if std::env::var("AMUX_SOCKET").is_err() {
        return Ok(());
    }
    let v: serde_json::Value = serde_json::from_str(&input).unwrap_or(serde_json::Value::Null);
    let event = v.get("hook_event_name").and_then(|e| e.as_str()).unwrap_or("");
    let text = |k: &str| v.get(k).and_then(|m| m.as_str()).map(str::to_string);
    let (kind, message) = match event {
        "Notification" => ("attention", text("message").or(Some("needs your input".into()))),
        "Stop" => ("done", Some("finished".to_string())),
        "UserPromptSubmit" | "PostToolUse" => ("working", None),
        "SessionEnd" => ("clear", None),
        _ => return Ok(()),
    };
    let pane = std::env::var("AMUX_PANE").ok().and_then(|p| p.parse().ok());
    let _ = send(&NotifyMsg { pane, kind: kind.into(), title: text("title"), message, hook: true });
    Ok(())
}

/// Claude Code settings that wire its hooks to amux. Passed with `--settings`
/// for panes started from a preset with `claude_hooks = true`, or printed by
/// `amux hooks claude` to paste into ~/.claude/settings.json.
pub fn claude_hooks_json() -> serde_json::Value {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "amux".into());
    let cmd = format!("'{}' notify --hook", exe.replace('\'', "'\\''"));
    let hook = serde_json::json!([{ "hooks": [{ "type": "command", "command": cmd, "timeout": 5 }] }]);
    serde_json::json!({
        "hooks": {
            "Notification": hook,
            "Stop": hook,
            "UserPromptSubmit": hook,
            "PostToolUse": hook,
            "SessionEnd": hook,
        }
    })
}

pub fn write_claude_hooks_file() -> Result<PathBuf> {
    let dir = socket_path().parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("claude-hooks.json");
    std::fs::write(&path, serde_json::to_string_pretty(&claude_hooks_json())?)?;
    Ok(path)
}

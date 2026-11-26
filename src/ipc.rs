//! Control socket. `amux notify`, agent hooks, `amux spawn/ls/read/...` and the
//! `amux mcp` tool server all talk to the running amux through it. Its path is
//! exported to every pane as AMUX_SOCKET, the pane's id as AMUX_PANE.
//!
//! One JSON request per connection, one JSON reply line back.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
    /// The agent's final message of the turn, if the hook could read it.
    #[serde(default)]
    pub reply: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SpawnReq {
    /// Pane asking (AMUX_PANE of the caller). Becomes the parent.
    #[serde(default)]
    pub from: Option<u32>,
    #[serde(default)]
    pub name: Option<String>,
    /// Prompt handed to the agent as its first message.
    #[serde(default)]
    pub task: Option<String>,
    #[serde(default)]
    pub preset: Option<String>,
    /// Shell command to run instead of an agent preset.
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    /// "split" (next to the caller, tiled) or "workspace" (its own tab).
    #[serde(default)]
    pub placement: Option<String>,
    /// Move keyboard focus to the new pane.
    #[serde(default)]
    pub focus: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Notify(NotifyMsg),
    Spawn(SpawnReq),
    List,
    Read {
        #[serde(default)]
        from: Option<u32>,
        pane: u32,
        #[serde(default)]
        lines: Option<usize>,
    },
    Send {
        #[serde(default)]
        from: Option<u32>,
        pane: u32,
        text: String,
        #[serde(default = "yes")]
        enter: bool,
    },
    Close {
        #[serde(default)]
        from: Option<u32>,
        pane: u32,
    },
}

fn yes() -> bool {
    true
}

pub fn socket_path() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::temp_dir().join(format!("amux-{}", unsafe { libc::getuid() }))
        });
    base.join("amux")
        .join(format!("{}.sock", std::process::id()))
}

pub fn listen(path: &Path, tx: Sender<AppEvent>) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    let _ = std::fs::remove_file(path);
    let listener =
        UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() {
                    return;
                }
                let has_op = serde_json::from_str::<Value>(&line)
                    .ok()
                    .is_some_and(|v| v.get("op").is_some());
                let parsed = if has_op {
                    serde_json::from_str::<Request>(&line)
                } else {
                    serde_json::from_str::<NotifyMsg>(&line).map(Request::Notify)
                };
                let reply = match parsed {
                    Ok(req) => {
                        let (rtx, rrx) = mpsc::channel();
                        if tx.send(AppEvent::Request(req, rtx)).is_err() {
                            return;
                        }
                        rrx.recv_timeout(Duration::from_secs(10))
                            .unwrap_or_else(
                                |_| json!({"ok": false, "error": "amux did not answer"}),
                            )
                            .to_string()
                    }
                    Err(e) => {
                        json!({"ok": false, "error": format!("bad request: {e}")}).to_string()
                    }
                };
                let _ = (&stream).write_all(format!("{reply}\n").as_bytes());
            });
        }
    });
    Ok(())
}

/// Send a request to the amux this process runs in. Errors carry amux's message.
pub fn request(req: &Request) -> Result<Value> {
    let path = std::env::var("AMUX_SOCKET").context("not inside amux (AMUX_SOCKET unset)")?;
    let mut s = UnixStream::connect(&path).with_context(|| format!("connecting {path}"))?;
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    s.write_all(line.as_bytes())?;
    let mut reply = String::new();
    BufReader::new(s).read_line(&mut reply)?;
    let reply = reply.trim();
    if reply == "ok" {
        return Ok(json!({"ok": true}));
    }
    let v: Value = serde_json::from_str(reply).with_context(|| format!("bad reply: {reply}"))?;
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

/// Ring a pane. Sent as a bare message (no "op"), which every amux version
/// understands, so hooks keep working in sessions started with an older binary.
pub fn send(msg: &NotifyMsg) -> Result<()> {
    let path = std::env::var("AMUX_SOCKET").context("not inside amux (AMUX_SOCKET unset)")?;
    let mut s = UnixStream::connect(&path).with_context(|| format!("connecting {path}"))?;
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

/// This process's pane, if it runs inside amux.
pub fn own_pane() -> Option<u32> {
    std::env::var("AMUX_PANE").ok().and_then(|p| p.parse().ok())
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

/// Claude Code settings that wire its hooks to amux. Passed with `--settings`
/// for panes started from a preset with `claude_hooks = true`, or printed by
/// `amux hooks claude` to paste into ~/.claude/settings.json.
pub fn claude_hooks_json() -> serde_json::Value {
    let cmd = format!("'{}' notify --hook", exe().replace('\'', "'\\''"));
    let hook =
        serde_json::json!([{ "hooks": [{ "type": "command", "command": cmd, "timeout": 5 }] }]);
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

fn exe() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "amux".into())
}

/// MCP config that gives a Claude pane the amux tools (`amux mcp` over stdio).
pub fn claude_mcp_json() -> Value {
    json!({ "mcpServers": { "amux": { "command": exe(), "args": ["mcp"] } } })
}

/// Tools that only look, allowed without a prompt. The rest (spawn, send,
/// close) go through Claude's permission prompt unless `ask` is off.
pub fn allowed_tools(ask: bool) -> Vec<String> {
    let all = [
        "list_agents",
        "read_agent",
        "wait_for_agents",
        "spawn_agent",
        "send_to_agent",
        "close_agent",
    ];
    let n = if ask { 3 } else { all.len() };
    all[..n].iter().map(|t| format!("mcp__amux__{t}")).collect()
}

/// Files handed to Claude panes: `--settings` (hooks + tool permissions) and
/// `--mcp-config`. Per amux process, since they depend on its config.
pub struct ClaudeFiles {
    pub settings: PathBuf,
    pub mcp: Option<PathBuf>,
}

pub fn write_claude_files(agents: &crate::config::AgentsConfig) -> Result<ClaudeFiles> {
    let sock = socket_path();
    let dir = sock.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let pid = std::process::id();
    let mut settings = claude_hooks_json();
    if agents.enabled {
        settings["permissions"] = json!({ "allow": allowed_tools(agents.ask_before_spawn) });
    }
    let settings_path = dir.join(format!("{pid}-claude-settings.json"));
    std::fs::write(&settings_path, serde_json::to_string_pretty(&settings)?)?;
    let mcp = if agents.enabled {
        let p = dir.join(format!("{pid}-claude-mcp.json"));
        std::fs::write(&p, serde_json::to_string_pretty(&claude_mcp_json())?)?;
        Some(p)
    } else {
        None
    };
    Ok(ClaudeFiles {
        settings: settings_path,
        mcp,
    })
}

pub fn remove_claude_files(f: &ClaudeFiles) {
    let _ = std::fs::remove_file(&f.settings);
    if let Some(m) = &f.mcp {
        let _ = std::fs::remove_file(m);
    }
}

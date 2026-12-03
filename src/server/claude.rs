use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::{Value, json};

/// Claude Code settings that wire its hooks to perch. Passed with `--settings`
/// for panes started from a preset with `claude_hooks = true`, or printed by
/// `perch hooks claude` to paste into ~/.claude/settings.json.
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
        .unwrap_or_else(|_| "perch".into())
}

/// MCP config that gives a Claude pane the perch tools (`perch mcp` over stdio).
pub fn claude_mcp_json() -> Value {
    json!({ "mcpServers": { "perch": { "command": exe(), "args": ["mcp"] } } })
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
    all[..n]
        .iter()
        .map(|t| format!("mcp__perch__{t}"))
        .collect()
}

/// Files handed to Claude panes: `--settings` (hooks + tool permissions) and
/// `--mcp-config`, scoped to one daemon environment.
pub struct ClaudeFiles {
    pub settings: PathBuf,
    pub mcp: Option<PathBuf>,
}

pub fn write_claude_files(
    socket: &Path,
    agents: &crate::config::AgentsConfig,
) -> Result<ClaudeFiles> {
    let dir = socket.parent().context("missing socket directory")?;
    std::fs::create_dir_all(dir)?;
    let env = socket
        .file_stem()
        .context("missing environment name")?
        .to_string_lossy();
    let mut settings = claude_hooks_json();
    if agents.enabled {
        settings["permissions"] = json!({ "allow": allowed_tools(agents.ask_before_spawn) });
    }
    let settings_path = dir.join(format!("{env}-claude-settings.json"));
    std::fs::write(&settings_path, serde_json::to_string_pretty(&settings)?)?;
    let mcp_path = dir.join(format!("{env}-claude-mcp.json"));
    let mcp = if agents.enabled {
        std::fs::write(&mcp_path, serde_json::to_string_pretty(&claude_mcp_json())?)?;
        Some(mcp_path)
    } else {
        let _ = std::fs::remove_file(mcp_path);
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

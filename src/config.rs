//! Config file (~/.config/perch/config.toml). Every field has a default, so an
//! empty or partial file is fine. The settings overlay writes it back.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Held around every read-modify-write of config.toml inside the daemon
/// (setup, ntfy, remote access), so one writer never drops another's change.
pub static CONFIG_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Take [`CONFIG_WRITE`]; a panicked holder left nothing half-written.
pub fn config_write_lock() -> std::sync::MutexGuard<'static, ()> {
    CONFIG_WRITE.lock().unwrap_or_else(|e| e.into_inner())
}
use ratatui::style::Color;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Prefix key, tmux style. Press it, then a key from [keys.prefix].
    pub prefix: String,
    /// Preset started for new workspaces and splits.
    pub default_preset: String,
    /// New splits start in the cwd of the focused pane.
    pub inherit_cwd: bool,
    /// Lines of scrollback kept per pane.
    pub scrollback: usize,
    /// Mouse: click to focus, wheel to scroll, forwarded to apps that ask for it.
    pub mouse: bool,
    /// Ask the outer terminal for the kitty keyboard protocol (shift+enter etc.).
    pub keyboard_enhancement: bool,
    /// Close a pane when its process exits with status 0.
    pub close_on_clean_exit: bool,
    /// Show each hotkey you press as a caption, for screencasts and demos.
    pub show_keys: bool,
    /// Ask before closing a pane or quitting the TUI.
    pub confirm_close: bool,
    pub sidebar: SidebarConfig,
    pub rings: RingConfig,
    pub notify: NotifyConfig,
    pub agents: AgentsConfig,
    pub schedules: ScheduleConfig,
    pub watchers: WatcherConfig,
    pub server: ServerConfig,
    pub connector: ConnectorConfig,
    pub dictation: DictationConfig,
    pub worktrees: WorktreesConfig,
    pub chats: ChatsConfig,
    pub theme: Theme,
    pub presets: Vec<Preset>,
    /// MCP servers handed to Claude and Codex agent panes (#84).
    pub mcp: Vec<McpServer>,
    pub skills: SkillsConfig,
    pub keys: Keys,
}

/// One `[[mcp]]` server (#84): a command (stdio) or a URL (streamable HTTP).
/// `env` and `headers` hold secrets: write-only, never sent to a client.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct McpServer {
    pub name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    /// Folders it is used in (and below); empty = every folder.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<PathBuf>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
}

/// `[skills]` (#84): skills left out of the composer's slash menu.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkillsConfig {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hidden: Vec<String>,
}

/// `[watchers]` (#30).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WatcherConfig {
    /// Watcher items running at once, over all watchers.
    pub max_concurrent: usize,
    /// The GitHub CLI.
    pub gh: String,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 2,
            gh: "gh".into(),
        }
    }
}

/// Scheduled agents (#26).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleConfig {
    /// Scheduled runs going at once; a run beyond it is skipped.
    pub max_concurrent: usize,
    /// A run missed while perch was down still starts (once) when perch
    /// comes back within this many seconds of it (at most a day).
    pub missed_grace_secs: u64,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 2,
            missed_grace_secs: 3600,
        }
    }
}

/// The remote connector (#39): MCP over HTTP for Claude web or ChatGPT. Only
/// `perch serve` opens it. Read at daemon start.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectorConfig {
    /// Its own loopback listener, e.g. "127.0.0.1:7879". Off when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    /// The https URL clients reach it under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    /// Hosts a sign-in may return to, besides claude.ai, claude.com and
    /// chatgpt.com.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redirect_hosts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Stop the daemon after the last pane is closed.
    pub exit_when_empty: bool,
    /// Loopback TCP listener for paired devices, e.g. "127.0.0.1:7878". Off when
    /// unset. Only `perch serve` opens it, never the auto-started daemon, and only
    /// on a loopback address: remote access goes through `tailscale serve`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    /// The URL clients use to reach the listener, e.g. the `tailscale serve`
    /// https URL. Its host and origin are allowed, and pairing QR codes use it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    /// Extra `Host` values (host:port) the listener accepts, against DNS rebinding.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_hosts: Vec<String>,
    /// Extra browser origins allowed to open a WebSocket, e.g. "tauri://localhost".
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_origins: Vec<String>,
    /// Largest file a client may upload into an agent pane's folder, in MiB.
    pub max_upload_mb: u64,
    /// Largest file a client may download from an agent pane's folder, in MiB.
    pub max_download_mb: u64,
    /// How other devices reach the listener, set from Settings or `perch remote`
    /// (#64). Unset: remote access is off.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteMethod>,
    /// The `tailscale` binary. Unset: looked up on `PATH`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tailscale: Option<PathBuf>,
    /// The HTTPS port `tailscale serve` uses for perch.
    pub tailscale_https_port: u16,
}

/// How other devices reach the loopback listener (#64). perch never binds a
/// non-loopback address: both methods put something in front of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteMethod {
    /// perch runs `tailscale serve` with HTTPS to the listener.
    Tailscale,
    /// Only the loopback listener, for a reverse proxy the user runs.
    Loopback,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            exit_when_empty: true,
            listen: None,
            public_url: None,
            allowed_hosts: Vec::new(),
            allowed_origins: Vec::new(),
            max_upload_mb: 25,
            max_download_mb: 100,
            remote: None,
            tailscale: None,
            tailscale_https_port: 443,
        }
    }
}

/// Dictation (#63): speech to text on the daemon's host. Read at daemon start,
/// and only from this file: no client can change what runs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DictationConfig {
    pub enabled: bool,
    /// The speech engine as an argument list (never run through a shell). It
    /// gets `{audio}` (a 16 kHz mono WAV), `{model}` (the model file), `{size}`
    /// and `{language}` filled in, and prints the text. Empty: `whisper-cli`
    /// from whisper.cpp.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Where `ggml-<size>.bin` Whisper models lie. Unset:
    /// `~/.local/share/perch/whisper`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub models_dir: Option<PathBuf>,
    /// The longest recording taken, in seconds (at most 600).
    pub max_seconds: u64,
}

impl Default for DictationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            command: Vec::new(),
            models_dir: None,
            max_seconds: 300,
        }
    }
}

/// Git worktrees perch creates for workspaces (#40). Read at daemon start.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorktreesConfig {
    /// Where new worktrees go. Absolute: `<dir>/<repo>/<branch>`. Relative:
    /// `<repo>/<dir>/<branch>`, inside the repository (add it to
    /// `.gitignore`). Unset: `<repo>.worktrees/<branch>` next to the repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
    /// Keys perch may import from a trusted worktree's root .env. An empty
    /// list leaves dotenv loading to the project.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env_keys: Vec<String>,
}

/// `[chats]` (#111): where a "No folder" chat gets its own empty folder.
/// Read from config.toml only: no client sets it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatsConfig {
    /// Absolute, or starting with `~/`. Unset: `~/perch/chats`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<PathBuf>,
}

impl ChatsConfig {
    /// The chats folder with `~` expanded, or why there is none (a relative
    /// path would depend on the daemon's own folder).
    pub fn resolved(&self) -> Result<PathBuf, String> {
        let home = || dirs::home_dir().ok_or_else(|| "no home folder for [chats] dir".to_string());
        let Some(dir) = &self.dir else {
            return Ok(home()?.join("perch").join("chats"));
        };
        let dir = if dir == Path::new("~") {
            home()?
        } else if let Ok(rest) = dir.strip_prefix("~") {
            home()?.join(rest)
        } else {
            dir.clone()
        };
        if !dir.is_absolute() {
            return Err(format!(
                "[chats] dir must be absolute or start with ~/: {}",
                dir.display()
            ));
        }
        // Chats move out of this folder by name: never the home folder or /.
        if dir.parent().is_none() || dirs::home_dir().is_some_and(|h| h == dir) {
            return Err(format!(
                "[chats] dir must be a folder of its own, not {}",
                dir.display()
            ));
        }
        Ok(dir)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SidebarConfig {
    pub visible: bool,
    pub width: u16,
    /// "left" or "right"
    pub position: String,
    pub show_cwd: bool,
    pub show_branch: bool,
    pub show_message: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RingConfig {
    /// Animate the attention ring.
    pub pulse: bool,
    /// Clear a ring as soon as you focus the pane (otherwise on first keypress).
    pub clear_on_focus: bool,
    /// Ring on terminal bell (BEL).
    pub on_bell: bool,
    /// Ring on OSC 9 / 99 / 777 desktop notifications from the app.
    pub on_osc: bool,
    /// Ring when an agent pane goes quiet (for agents without hooks).
    pub on_idle: bool,
    /// Seconds of silence after output before an agent counts as idle.
    pub idle_secs: u64,
    /// Process names treated as agents for idle detection.
    pub agents: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyConfig {
    /// Forward rings to the outer terminal so it can raise a desktop
    /// notification, also across ssh: "osc9", "osc777", "osc99", "bell", "none".
    pub terminal: String,
    /// Only forward terminal notifications while the pane is not focused.
    pub only_unfocused: bool,
    /// Optional shell command run by the daemon on every ring, even when detached.
    /// Gets PERCH_TITLE, PERCH_MESSAGE, PERCH_RING_KIND, PERCH_PANE and PERCH_WORKSPACE.
    pub command: String,
    /// An ntfy topic URL (https) the daemon posts every ring to (#35).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ntfy_url: Option<String>,
    /// A bearer token for `ntfy_url`. Never sent to clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ntfy_token: Option<String>,
}

/// Agents driving perch themselves (the `perch mcp` tools and `perch spawn`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentsConfig {
    /// Give Claude panes the perch tools (spawn, list, read, send, wait, close).
    pub enabled: bool,
    /// Preset a spawned agent runs when the caller names none.
    pub preset: String,
    /// Most spawned agents alive at once, across all workspaces.
    pub max_agents: usize,
    /// Panes per workspace before spawned agents go to an overflow workspace.
    pub max_per_workspace: usize,
    /// How deep agents may nest (an agent spawning agents that spawn agents).
    pub max_depth: usize,
    /// Let agents read and type into any pane, not only the ones they spawned.
    pub control_any: bool,
    /// Ask before an agent's spawn/send/close tool call (Claude's own permission prompt).
    pub ask_before_spawn: bool,
    /// Providers an agent pane continues on, in order, when its provider
    /// stops at a usage limit (e.g. `["codex"]`). Empty (the default): the
    /// pane only offers it. On, the transcript of the conversation, including
    /// tool output the old provider saw (file contents, command output),
    /// goes to the other vendor as soon as a limit hits, without a click.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fallback: Vec<String>,
    /// Resume an agent parked at a usage limit once the limit resets (#31),
    /// when the provider said when; otherwise the pane offers "Resume now".
    pub auto_resume: bool,
    /// Seconds after the reported reset before perch resumes (30 to 3600).
    pub resume_margin_secs: u64,
    /// Context use, in percent, from which an agent pane offers "Continue in
    /// new thread" (#57): a short brief the agent writes, to start a fresh
    /// thread from. 0 turns the offer off; values over 100 count as 100.
    pub handoff_at: u8,
    /// Settle or archive idle agent threads after this many days. Zero disables each rule.
    pub settle_after_days: u16,
    pub archive_after_days: u16,
    /// Turns mentioned profiles may start for each other before the room
    /// waits for you (#36). 0: only you bring agents in; at most 20.
    pub room_turns: u8,
}

impl AgentsConfig {
    /// `handoff_at` as a percentage, or None when the offer is off.
    pub fn continue_at(&self) -> Option<u8> {
        (self.handoff_at > 0).then_some(self.handoff_at.min(100))
    }
}

impl Default for AgentsConfig {
    fn default() -> Self {
        AgentsConfig {
            enabled: true,
            preset: "claude".into(),
            max_agents: 12,
            max_per_workspace: 6,
            max_depth: 2,
            control_any: false,
            ask_before_spawn: true,
            fallback: Vec::new(),
            auto_resume: true,
            resume_margin_secs: 60,
            handoff_at: 70,
            settle_after_days: 0,
            archive_after_days: 0,
            room_turns: 4,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Theme {
    /// "dark" or "light": which set of the web client's colour tokens.
    pub variant: String,
    /// Colours below: empty follows the variant's token.
    pub accent: String,
    pub attention: String,
    pub working: String,
    pub done: String,
    pub error: String,
    pub muted: String,
    pub border: String,
    pub sidebar_bg: String,
    pub status_bg: String,
    /// "rounded", "plain", "thick", "double"
    pub border_style: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Preset {
    pub name: String,
    /// Empty = $SHELL.
    #[serde(default)]
    pub command: Vec<String>,
    /// Launch claude with perch hooks (`--settings`), so rings come from
    /// Claude Code itself instead of heuristics.
    #[serde(default)]
    pub claude_hooks: bool,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Run as a structured agent pane with this provider ("claude", "codex"
    /// or "acp") instead of a terminal; `command` is then the agent's program
    /// (for codex only the program, e.g. a full path; perch adds `app-server`;
    /// for acp the agent's whole ACP command, e.g. `["opencode", "acp"]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Agent panes: `--model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Agent panes: the permission mode. Claude: `--permission-mode` (default,
    /// acceptEdits or plan). Codex: default, untrusted or read-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// Switched off in the Providers tab (#76): nothing new starts from it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    /// Agent panes: extra model ids offered next to the provider's own (#76).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Keys {
    /// action = [keys] after the prefix
    pub prefix: BTreeMap<String, Vec<String>>,
    /// action = [keys] without prefix
    pub direct: BTreeMap<String, Vec<String>>,
}

fn map(pairs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
    pairs
        .iter()
        .map(|(a, ks)| (a.to_string(), ks.iter().map(|k| k.to_string()).collect()))
        .collect()
}

impl Default for Keys {
    fn default() -> Self {
        Keys {
            prefix: map(&[
                ("new_workspace", &["c"]),
                ("launcher", &["a"]),
                ("split_right", &["|", "%"]),
                ("split_down", &["-", "\""]),
                ("close_pane", &["x"]),
                ("focus_left", &["left", "h"]),
                ("focus_right", &["right", "l"]),
                ("focus_up", &["up", "k"]),
                ("focus_down", &["down", "j"]),
                ("resize_left", &["H", "shift+left"]),
                ("resize_right", &["L", "shift+right"]),
                ("resize_up", &["K", "shift+up"]),
                ("resize_down", &["J", "shift+down"]),
                ("zoom", &["z"]),
                ("next_workspace", &["n"]),
                ("prev_workspace", &["p"]),
                ("next_attention", &["u"]),
                ("inbox", &["i"]),
                ("rename_workspace", &["r", ","]),
                ("settings", &["s"]),
                ("scroll_mode", &["["]),
                ("toggle_sidebar", &["b"]),
                ("focus_sidebar", &["tab", "w"]),
                ("palette", &["ctrl+k"]),
                ("help", &["?"]),
                ("mode_picker", &["m"]),
                ("continue_thread", &["N"]),
                ("home", &["o"]),
                ("detach", &["d"]),
                ("quit", &["q"]),
                ("workspace_1", &["1"]),
                ("workspace_2", &["2"]),
                ("workspace_3", &["3"]),
                ("workspace_4", &["4"]),
                ("workspace_5", &["5"]),
                ("workspace_6", &["6"]),
                ("workspace_7", &["7"]),
                ("workspace_8", &["8"]),
                ("workspace_9", &["9"]),
            ]),
            direct: map(&[
                ("focus_left", &["alt+left"]),
                ("focus_right", &["alt+right"]),
                ("focus_up", &["alt+up"]),
                ("focus_down", &["alt+down"]),
                ("next_attention", &["alt+u"]),
                ("toggle_sidebar", &["f2"]),
                ("palette", &["ctrl+k"]),
                ("workspace_1", &["alt+1"]),
                ("workspace_2", &["alt+2"]),
                ("workspace_3", &["alt+3"]),
                ("workspace_4", &["alt+4"]),
                ("workspace_5", &["alt+5"]),
                ("workspace_6", &["alt+6"]),
                ("workspace_7", &["alt+7"]),
                ("workspace_8", &["alt+8"]),
                ("workspace_9", &["alt+9"]),
            ]),
        }
    }
}

impl Config {
    /// Whether config.toml holds a secret, so it must stay private (0600).
    pub fn has_secrets(&self) -> bool {
        self.notify.ntfy_token.is_some()
            || self.presets.iter().any(|p| !p.env.is_empty())
            || self
                .mcp
                .iter()
                .any(|m| !m.env.is_empty() || !m.headers.is_empty())
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            prefix: "ctrl+b".into(),
            default_preset: "shell".into(),
            inherit_cwd: true,
            scrollback: 10_000,
            mouse: true,
            keyboard_enhancement: true,
            close_on_clean_exit: true,
            show_keys: false,
            confirm_close: true,
            sidebar: SidebarConfig::default(),
            rings: RingConfig::default(),
            notify: NotifyConfig::default(),
            agents: AgentsConfig::default(),
            schedules: ScheduleConfig::default(),
            watchers: WatcherConfig::default(),
            server: ServerConfig::default(),
            connector: ConnectorConfig::default(),
            dictation: DictationConfig::default(),
            worktrees: WorktreesConfig::default(),
            chats: ChatsConfig::default(),
            theme: Theme::default(),
            mcp: Vec::new(),
            skills: SkillsConfig::default(),
            presets: vec![
                Preset {
                    name: "shell".into(),
                    command: vec![],
                    claude_hooks: false,
                    env: BTreeMap::new(),
                    ..Preset::default()
                },
                Preset {
                    name: "claude".into(),
                    command: vec!["claude".into()],
                    claude_hooks: true,
                    env: BTreeMap::new(),
                    ..Preset::default()
                },
                Preset {
                    name: "codex".into(),
                    command: vec!["codex".into()],
                    claude_hooks: false,
                    env: BTreeMap::new(),
                    ..Preset::default()
                },
                Preset {
                    name: "claude-agent".into(),
                    command: vec!["claude".into()],
                    agent: Some("claude".into()),
                    permission_mode: Some("default".into()),
                    ..Preset::default()
                },
                Preset {
                    name: "codex-agent".into(),
                    command: vec!["codex".into()],
                    agent: Some("codex".into()),
                    permission_mode: Some("default".into()),
                    ..Preset::default()
                },
                Preset {
                    name: "opencode-agent".into(),
                    command: vec!["opencode".into(), "acp".into()],
                    agent: Some("acp".into()),
                    permission_mode: Some("default".into()),
                    ..Preset::default()
                },
            ],
            keys: Keys::default(),
        }
    }
}

impl Default for SidebarConfig {
    fn default() -> Self {
        SidebarConfig {
            visible: true,
            width: 30,
            position: "left".into(),
            show_cwd: true,
            show_branch: true,
            show_message: true,
        }
    }
}

impl Default for RingConfig {
    fn default() -> Self {
        RingConfig {
            pulse: true,
            clear_on_focus: true,
            on_bell: true,
            on_osc: true,
            on_idle: true,
            idle_secs: 6,
            agents: [
                "claude",
                "codex",
                "gemini",
                "aider",
                "opencode",
                "amp",
                "goose",
                "cursor-agent",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        }
    }
}

impl Default for NotifyConfig {
    fn default() -> Self {
        NotifyConfig {
            terminal: "osc9".into(),
            only_unfocused: true,
            command: String::new(),
            ntfy_url: None,
            ntfy_token: None,
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Theme {
            variant: "dark".into(),
            accent: String::new(),
            attention: String::new(),
            working: String::new(),
            done: String::new(),
            error: String::new(),
            muted: String::new(),
            border: String::new(),
            sidebar_bg: String::new(),
            status_bg: String::new(),
            border_style: "rounded".into(),
        }
    }
}

/// Where the config is saved: $PERCH_CONFIG_DIR or ~/.config/perch.
pub fn config_dir() -> PathBuf {
    if let Some(d) = crate::compat::env_var_os("CONFIG_DIR") {
        return PathBuf::from(d);
    }
    base_config_dir().join("perch")
}

fn base_config_dir() -> PathBuf {
    dirs::config_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Where the config is read from: like [`config_path`], but falls back to the
/// legacy dir while the new one does not exist yet.
fn read_config_path() -> PathBuf {
    let new = config_dir();
    if crate::compat::env_var_os("CONFIG_DIR").is_some() {
        return new.join("config.toml");
    }
    let (dir, legacy) = crate::compat::read_config_dir(&base_config_dir(), &new);
    if legacy {
        crate::compat::hint_legacy_config(&dir, &new);
    }
    dir.join("config.toml")
}

impl Config {
    pub fn load() -> Result<(Config, Option<String>)> {
        Config::load_from(&read_config_path())
    }

    pub fn load_from(path: &Path) -> Result<(Config, Option<String>)> {
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(c) => Ok((c, None)),
                // A broken config should not lock you out: run on defaults, say why.
                Err(e) => Ok((
                    Config::default(),
                    Some(format!("config error, using defaults: {}", e.message())),
                )),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Config::default(), None)),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Always writes to the new dir, never into a legacy one.
    pub fn save(&self) -> Result<PathBuf> {
        let path = config_path();
        self.save_to(&path)?;
        Ok(path)
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        self.save_to_mode(path, false)
    }

    /// Write atomically: a private temp file in the same folder, synced, then
    /// renamed over `path`, so no reader sees half a file (#35). The file
    /// keeps its mode; `private` (it holds a secret) makes it 0600 before a
    /// single byte is written.
    pub fn save_to_mode(&self, path: &Path, private: bool) -> Result<()> {
        use std::io::Write;
        let dir = path.parent().context("config path has no parent")?;
        std::fs::create_dir_all(dir)?;
        let body = toml::to_string_pretty(self)?;
        let body = format!("# perch config - edit here or with prefix + s\n\n{body}");
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            let kept = std::fs::metadata(path).map(|m| m.permissions().mode() & 0o777);
            if private {
                0o600
            } else {
                kept.unwrap_or(0o644)
            }
        };
        let name = path.file_name().context("config path has no file name")?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let tmp = dir.join(format!(
            ".{}.{}-{nanos}.tmp",
            name.to_string_lossy(),
            std::process::id()
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let written = (|| -> Result<()> {
            let mut file = options
                .open(&tmp)
                .with_context(|| format!("creating {}", tmp.display()))?;
            file.write_all(body.as_bytes())?;
            file.sync_all()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            std::fs::rename(&tmp, path)?;
            Ok(())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    /// The preset called `name`, unless it is switched off.
    pub fn preset(&self, name: &str) -> Option<&Preset> {
        self.presets.iter().find(|p| p.name == name && !p.disabled)
    }
}

pub fn parse_color(s: &str) -> Color {
    let s = s.trim();
    if let Some(hex) = s.strip_prefix('#')
        && hex.len() == 6
        && let Ok(v) = u32::from_str_radix(hex, 16)
    {
        return Color::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8);
    }
    if let Ok(i) = s.parse::<u8>() {
        return Color::Indexed(i);
    }
    s.parse::<Color>().unwrap_or(Color::Reset)
}

pub use crate::theme::Palette;

pub fn shorten_path(p: &Path) -> String {
    let s = p.display().to_string();
    if let Ok(home) = std::env::var("HOME") {
        if s == home {
            return "~".into();
        }
        if let Some(rest) = s.strip_prefix(&format!("{home}/")) {
            return format!("~/{rest}");
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_legacy_config_and_saves_to_new_dir() {
        let base = tempfile::tempdir().unwrap();
        let new = base.path().join("perch");
        let legacy = base.path().join("amux");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("config.toml"), "default_preset = \"legacy\"\n").unwrap();

        let (dir, is_legacy) = crate::compat::read_config_dir(base.path(), &new);
        assert!(is_legacy);
        let (cfg, warning) = Config::load_from(&dir.join("config.toml")).unwrap();
        assert!(warning.is_none());
        assert_eq!(cfg.default_preset, "legacy");

        cfg.save_to(&new.join("config.toml")).unwrap();
        assert_eq!(
            std::fs::read_to_string(legacy.join("config.toml")).unwrap(),
            "default_preset = \"legacy\"\n"
        );
        let (dir, is_legacy) = crate::compat::read_config_dir(base.path(), &new);
        assert_eq!((dir.as_path(), is_legacy), (new.as_path(), false));
        let (cfg, _) = Config::load_from(&dir.join("config.toml")).unwrap();
        assert_eq!(cfg.default_preset, "legacy");
    }
}

#[cfg(all(test, unix))]
mod save_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::Config;

    #[test]
    fn saving_is_atomic_keeps_the_mode_and_goes_private_for_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        Config::default().save_to(&path).unwrap();
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o644);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        Config::default().save_to(&path).unwrap();
        assert_eq!(mode(&path), 0o640);
        Config::default().save_to_mode(&path, true).unwrap();
        assert_eq!(mode(&path), 0o600);
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "no temp file stays behind");
    }
}

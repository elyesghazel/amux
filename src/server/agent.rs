//! Structured agent panes: Claude Code in stream-json mode, or Codex through
//! `codex app-server` (see `codex.rs`), driven over stdio.
//!
//! The daemon starts `claude -p` with stream-json in and out and the control
//! protocol for permission prompts (`--permission-prompt-tool stdio`), turns
//! its messages into provider-neutral events, and renders the same events as
//! plain text into the pane's screen so terminal clients can follow along.
//!
//! Everything that comes out of the agent is untrusted: strings are clipped,
//! control characters never reach a terminal, and clients render them as text.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{Value, json};

use crate::layout::PaneId;
use crate::proto::{
    AgentDecision, AgentLimit, AgentMeta, AgentMeters, AgentPlan, AgentProfileMeta,
    PendingPermission,
};

use super::profiles;

use super::ServerEvent;

mod acp;
pub mod brief;
mod codex;
pub mod commands;
mod meters;
pub mod plan;
pub mod usage;

pub use brief::{Brief, BriefPhase, Links};

/// Longest stdout line read from an agent; longer lines are dropped.
pub const MAX_LINE: usize = 4 << 20;
/// Longest text kept in one event (assistant text, tool output).
pub const MAX_TEXT: usize = 32 << 10;
/// Longest tool input (as JSON) kept in an event or the pane metadata.
pub const MAX_INPUT_JSON: usize = 16 << 10;
/// Longest tool input a permission request may have. Its `permission` event
/// carries it whole, so the chat view shows exactly what Allow sends; larger
/// requests are denied at once, since nobody could review them.
pub const MAX_PERMISSION_INPUT: usize = 256 << 10;
/// A tool input whose compact JSON is longer than this needs the full view
/// before it can be allowed, like a multi-line or truncated one.
pub const REVIEW_INPUT: usize = 1024;
/// The terminal view prints a permission request's whole input when its
/// pretty JSON has at most this many lines and bytes.
const TERMINAL_INPUT_LINES: usize = 40;
const TERMINAL_INPUT_BYTES: usize = 4096;
/// Longest prompt a client may send.
pub const MAX_PROMPT: usize = 64 << 10;
/// Open permission requests per agent; more are denied at once.
pub const MAX_PENDING: usize = 16;
/// Longest deny message a client may send back to the agent.
pub const MAX_MESSAGE: usize = 2 << 10;
/// Events each agent keeps in memory for fast replay.
pub const MEMORY_EVENTS: usize = 1000;
/// The prefix of perch's `get_context_usage` request ids.
const CONTEXT_REQUEST: &str = "perch-context-";
/// The id of the `initialize` request, whose answer lists the commands.
const INIT_REQUEST: &str = "perch-init";
const STDIN_QUEUE: usize = 64;
const STDERR_TAIL: usize = 2048;

/// Claude permission modes a preset (and so a schedule, or an agent a pane
/// spawns) may use. `auto` and `bypassPermissions` are never among them.
pub const PERMISSION_MODES: &[&str] = &["default", "acceptEdits", "plan"];

/// Every Claude permission mode an agent pane may run in. `auto` and
/// `bypassPermissions` only when a full-scope client outside every pane
/// chose them (`AgentSpec::chosen_mode`), Bypass after an explicit confirm.
pub const CLAUDE_MODES: &[&str] = &[
    "default",
    "acceptEdits",
    "plan",
    "auto",
    "bypassPermissions",
];

/// Claude modes that run tools without asking: only a client outside every
/// pane may prompt an agent in one of them.
pub const ELEVATED_MODES: &[&str] = &["auto", "bypassPermissions"];

/// The permission modes `provider` can run in when a client picks one.
pub fn provider_modes(provider: &str) -> &'static [&'static str] {
    if provider == "codex" {
        codex::CODEX_MODES
    } else if provider == "acp" {
        acp::ACP_MODES
    } else {
        CLAUDE_MODES
    }
}

/// The stricter of a stored permission mode and `default`, for a stored
/// spec whose preset is gone: a looser mode (`acceptEdits`) or one perch
/// doesn't know becomes `default`.
pub fn stricter_mode(provider: &str, mode: &str) -> String {
    let stricter: &[&str] = if provider == "codex" {
        &["untrusted", "read-only"]
    } else if provider == "acp" {
        &[]
    } else {
        &["plan"]
    };
    if stricter.contains(&mode) {
        mode.into()
    } else {
        "default".into()
    }
}

/// The agent providers perch can drive.
pub const PROVIDERS: &[&str] = &["claude", "codex", "acp"];

fn validate_model(model: Option<&str>) -> Result<(), String> {
    if let Some(model) = model
        && (model.is_empty()
            || model.len() > 100
            // Never read as a flag: `--model` and its value are two arguments.
            || model.starts_with('-')
            || !model
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-[]".contains(c)))
    {
        return Err(
            "model names use letters, digits and . _ - [ ] only, and don't start with -".into(),
        );
    }
    Ok(())
}

/// Reasoning effort levels each provider takes (#77): Claude's `--effort`,
/// Codex's per-turn `effort`.
pub const CLAUDE_EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub const CODEX_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];

pub fn provider_efforts(provider: &str) -> &'static [&'static str] {
    match provider {
        "codex" => CODEX_EFFORTS,
        "claude" => CLAUDE_EFFORTS,
        _ => &[],
    }
}

/// An effort is one of the provider's own levels, nothing else: it becomes
/// an argument or a protocol field.
pub fn validate_effort(provider: &str, effort: Option<&str>) -> Result<(), String> {
    match effort {
        Some(e) if !provider_efforts(provider).contains(&e) => Err(format!(
            "{provider} agents have no reasoning effort '{}' (only {})",
            plain(e),
            provider_efforts(provider).join(", ")
        )),
        _ => Ok(()),
    }
}

/// One line of agent output, parsed on the reader thread.
pub enum Line {
    Json(Value),
    Invalid,
    Oversize,
}

/// How to start an agent: the provider and its command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSpec {
    /// "claude" (`claude -p` in stream-json mode) or "codex" (`codex app-server`).
    pub provider: String,
    /// The program and any extra arguments, e.g. `["claude"]`.
    pub program: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// The preset's extra environment.
    pub env: Vec<(String, String)>,
    pub model: Option<String>,
    /// Reasoning effort picked in a client (#77); `None` is the provider's
    /// default. Never stored: a restored agent starts at its default.
    pub effort: Option<String>,
    pub permission_mode: String,
    /// The mode was chosen in a client (full scope, outside every pane), not
    /// taken from a preset: only then may it be `auto` or `bypassPermissions`.
    /// Never stored: a restored or handed-off agent takes its preset's mode.
    pub chosen_mode: bool,
    /// Load the project's own settings (`.claude/settings*.json`, `.mcp.json`):
    /// only in a folder trusted in perch. Decided before each start, never stored.
    pub project_settings: bool,
}

impl AgentSpec {
    /// The folder the agent runs in: its `cwd` when that is a folder. Never
    /// home by default: an agent pane without a folder doesn't start.
    pub fn workdir(&self) -> Option<PathBuf> {
        self.cwd.clone().filter(|p| p.is_dir())
    }

    /// The folder to start in, or why there is none.
    pub fn start_dir(&self) -> Result<PathBuf, String> {
        match &self.cwd {
            None => Err(
                "an agent pane needs a folder to run in: give it one, or start it from a pane \
                 that has one"
                    .into(),
            ),
            Some(dir) if !dir.is_dir() => Err(format!(
                "{} is not a folder; the agent was not started",
                dir.display()
            )),
            Some(dir) => Ok(dir.clone()),
        }
    }

    /// Take `mode`, picked in a client (full scope, outside every pane),
    /// instead of the preset's. Bypass only with `confirm_bypass`.
    pub fn choose_mode(&mut self, mode: &str, confirm_bypass: bool) -> Result<(), String> {
        if !provider_modes(&self.provider).contains(&mode) {
            return Err(format!(
                "{} agents have no permission mode '{}'",
                self.provider,
                plain(mode)
            ));
        }
        if mode == "bypassPermissions" && !confirm_bypass {
            return Err(
                "Bypass runs every tool without asking: it needs an explicit confirm".into(),
            );
        }
        self.permission_mode = mode.to_string();
        self.chosen_mode = true;
        self.validate()
    }

    pub fn validate(&self) -> Result<(), String> {
        if !PROVIDERS.contains(&self.provider.as_str()) {
            return Err(format!(
                "agent provider '{}' is not supported (only {})",
                self.provider,
                PROVIDERS.join(", ")
            ));
        }
        if self.program.first().is_none_or(|p| p.is_empty()) {
            return Err("agent command is empty".into());
        }
        if self.provider == "codex" {
            return codex::validate(self);
        }
        if self.provider == "acp" {
            return acp::validate(self);
        }
        if let Some(arg) = self.program[1..].iter().find(|a| forbidden_arg(a)) {
            return Err(format!(
                "agent commands can't carry '{arg}': perch sets the permission mode, prompt tool and \
                 setting sources itself, and never bypasses permissions"
            ));
        }
        let mode = self.permission_mode.as_str();
        if !self.chosen_mode && CLAUDE_MODES.contains(&mode) && !PERMISSION_MODES.contains(&mode) {
            return Err(format!(
                "presets and schedules never run in {mode}: pick Auto or Bypass for one agent \
                 in a client instead"
            ));
        }
        if !CLAUDE_MODES.contains(&mode) {
            return Err(format!(
                "permission mode '{}' is not one of {}",
                self.permission_mode,
                CLAUDE_MODES.join(", ")
            ));
        }
        validate_model(self.model.as_deref())?;
        validate_effort(&self.provider, self.effort.as_deref())
    }

    /// The full command line. `--permission-prompt-tool stdio` is always there:
    /// without it a stream-json session denies tools without asking anyone.
    pub fn argv(&self, resume: Option<&str>) -> Vec<String> {
        if self.provider == "codex" {
            // Codex resumes over the protocol (`thread/resume`), not argv.
            return codex::argv(self);
        }
        if self.provider == "acp" {
            // The agent's own ACP command; sessions load over the protocol.
            return self.program.clone();
        }
        let mut argv = self.program.clone();
        argv.extend(
            [
                "-p",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--permission-prompt-tool",
                "stdio",
                "--permission-mode",
            ]
            .map(String::from),
        );
        argv.push(self.permission_mode.clone());
        if !self.project_settings {
            // An untrusted folder: user settings only, and no MCP servers but
            // ours (none), so the folder's hooks, rules and servers stay off.
            argv.extend(["--setting-sources", "user", "--strict-mcp-config"].map(String::from));
        }
        if let Some(model) = &self.model {
            argv.push("--model".into());
            argv.push(model.clone());
        }
        if let Some(effort) = &self.effort {
            argv.push("--effort".into());
            argv.push(effort.clone());
        }
        // One argument with `=`: an id can never be read as another flag.
        if let Some(session) = resume.filter(|s| valid_session_id(s)) {
            argv.push(format!("--resume={session}"));
        }
        argv
    }
}

/// Arguments a preset's command may not add: they would turn permission
/// prompts off, answer them some other way, or load settings and MCP servers
/// perch didn't choose. Checked as `--flag` and `--flag=value`.
const FORBIDDEN_FLAGS: &[&str] = &[
    "--permission-mode",
    "--allowedTools",
    "--allowed-tools",
    "--disallowedTools",
    "--disallowed-tools",
    "--settings",
    "--setting-sources",
    "--mcp-config",
    "--permission-prompt-tool",
];

pub(super) fn forbidden_arg(arg: &str) -> bool {
    let flag = arg.split_once('=').map_or(arg, |(flag, _)| flag);
    arg.to_ascii_lowercase().contains("dangerously")
        || FORBIDDEN_FLAGS.iter().any(|f| f.eq_ignore_ascii_case(flag))
}

/// Claude's session ids are UUIDs. perch keeps and passes on only ids made of
/// letters, digits, `-` and `_` (OpenCode's ACP ids), at most 64 long, so one from a misbehaving agent
/// can't become another argument or a path.
pub fn valid_session_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// A random id for an agent, stable across daemon restarts. Fails when the
/// system has no randomness to give: a fixed id would collide with another
/// agent's history, and as a transcript nonce it could be guessed.
pub fn new_agent_id() -> Result<String, String> {
    let mut bytes = [0u8; 12];
    getrandom::fill(&mut bytes).map_err(|e| format!("no random bytes: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// A permission request the agent is blocked on.
pub struct Pending {
    pub meta: PendingPermission,
    /// The tool input exactly as asked, echoed back as `updatedInput`.
    pub input: Value,
    /// `permission_suggestions` exactly as offered, for "always allow".
    pub suggestions: Vec<Value>,
}

/// A provider this thread ran on before a handoff (#55), kept so the thread
/// can switch back to it and resume that provider's own session.
#[derive(Debug, Clone)]
pub struct Parked {
    /// The preset it ran from: its command and env are read from it again.
    pub preset: String,
    pub spec: AgentSpec,
    pub session_id: Option<String>,
    /// The id of the last event before the switch: what came after is new to it.
    pub left_at: u64,
    /// It stopped at a usage limit: never switched back to automatically.
    pub limited: bool,
}

struct Proc {
    _profile_prompt: Option<tempfile::NamedTempFile>,
    profile_session: Option<String>,
    child: Child,
    stdin: SyncSender<Vec<u8>>,
    /// One entry per line read but not yet handled (see `LINES_IN_FLIGHT`).
    lines: Receiver<()>,
}

/// Lines (each up to `MAX_LINE`) one agent may have waiting in the daemon's
/// event queue. Its reader waits for the daemon beyond that, so a flooding
/// agent holds at most this many lines in memory and can't crowd others out.
pub const LINES_IN_FLIGHT: usize = 4;

/// An automatic resume after a usage limit (#31).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoResumed {
    /// Automatic resumes in this parking episode that hit the limit again
    /// right away.
    pub count: u32,
    /// When it resumed (Unix seconds).
    pub at: u64,
    /// The `resume_at` it resumed for.
    pub resume_at: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct CodexForkPoint {
    pub thread: String,
    pub turn: String,
}

pub struct AgentPane {
    /// Stable id: event cursors and the store are keyed by it, not the pane.
    pub id: String,
    pub spec: AgentSpec,
    pub session_id: Option<String>,
    /// The model the agent reported.
    pub model: Option<String>,
    proc: Option<Proc>,
    /// Bumped per process, so lines from an old process are ignored.
    pub generation: u64,
    pub busy: bool,
    /// The newest events as JSON, oldest first.
    tail: VecDeque<(u64, Arc<str>)>,
    pub last_id: u64,
    pub pending: Vec<Pending>,
    pub editor: Editor,
    next_request: u64,
    /// The number the next permission request gets (`/allow N`).
    next_number: u64,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    /// The `codex app-server` session state; None for Claude.
    codex: Option<codex::Codex>,
    /// Native history to copy before the new pane can send prompts.
    pub(super) codex_fork: Option<CodexForkPoint>,
    /// Resuming a fork with missing native history must never start empty.
    pub(super) strict_codex_resume: bool,
    /// An edit waits for native verification, and expires if its process stops.
    pub(super) fork_replacement: Option<String>,
    /// When the daemon first saw this process waiting for its fork (#81).
    pub(super) fork_since: Option<std::time::Instant>,
    /// The ACP session state; None for other providers.
    acp: Option<acp::Acp>,
    /// The preset the current provider runs from (the pane's label at first).
    pub preset: String,
    /// Providers the thread ran on before (#55), one entry per provider.
    pub parked: Vec<Parked>,
    /// The provider stopped at a usage limit (see `AgentMeta::limit`).
    pub limit: Option<AgentLimit>,
    /// The last automatic resume after a usage limit (#31), until a prompt
    /// of anyone else's: lets `park` tell a provider that keeps refusing.
    pub auto_resumed: Option<AutoResumed>,
    /// Claude reported a usage limit during the turn: `(reason, resets_at)`,
    /// turned into a `limit` event when the turn's result arrives.
    limit_hit: Option<(String, Option<u64>)>,
    /// The provider's newest word on its plan (#65), taken by the server.
    pub usage_report: Option<usage::UsageReport>,
    /// Codex's answer to spending a limit reset: its outcome, or why there
    /// is none.
    pub reset_answer: Option<Result<String, String>>,
    /// When the plan was last asked about, in ms.
    usage_asked: Option<u64>,
    /// The newest `text` event of the running turn: the pane's reply when
    /// the turn ends without a result text of its own (ACP, Codex).
    pub turn_text: Option<String>,
    /// Context, tokens, cost, compactions and run time (see `meters.rs`).
    pub meters: AgentMeters,
    /// The meters as last written to the store.
    pub saved_meters: AgentMeters,
    /// The agent's newest todo list (#46, see `plan.rs`).
    pub plan: Option<AgentPlan>,
    /// The plan as last written to the store.
    pub saved_plan: Option<AgentPlan>,
    /// Prompts waiting for the running turn to end (#80), next first.
    pub queue: Vec<crate::proto::QueuedPrompt>,
    pub next_queued: u64,
    /// The user stopped a turn: queued prompts wait for an add or a send.
    pub queue_held: bool,
    /// Claude: the model of the newest main-loop message, the one whose
    /// context the meter shows (sub-agents have their own).
    main_model: Option<String>,
    /// Claude: the model `meters.context_window` belongs to.
    window_model: Option<String>,
    /// Restart in the spec's mode once the turn ends: Bypass was left
    /// mid-turn (#62), and only a new process surely runs without it.
    pub relaunch: bool,
    /// Set while the running turn was started by the user or a room (#36):
    /// its reply may bring other members of the room in.
    pub room: Option<super::rooms::RoomTurn>,
    /// The handoff brief asked for (#57).
    pub brief: Option<Brief>,
    /// `[agents] handoff_at` as a percentage, None when off (#57).
    pub continue_at: Option<u8>,
    /// Flags perch adds to every Claude process of this pane: the limits of
    /// a watcher run (#30).
    pub run_args: Vec<String>,
    /// The MCP servers of the running process (#84); its config file lives
    /// as long as this does. Never stored.
    pub mcp: super::mcp_servers::McpLaunch,
    /// Started by a watcher (#30): no MCP servers (#84). Never stored; a
    /// restored one is found by its watcher item.
    pub watcher_run: bool,
    /// Continued in / continued from another thread (#57).
    pub links: Links,
    /// Workspace to rejoin if it still exists in this daemon.
    pub archived_from: Option<crate::proto::WorkspaceId>,
    pub(super) profile: Option<profiles::Binding>,
    pub(super) profile_meta: Option<AgentProfileMeta>,
    pub(super) memory: super::memory::ThreadMemory,
    /// The provider's slash commands, as it reported them (#82).
    pub commands: Vec<commands::SlashCommand>,
}

impl AgentPane {
    pub fn new(id: String, spec: AgentSpec) -> Self {
        Self {
            id,
            spec,
            session_id: None,
            model: None,
            proc: None,
            generation: 0,
            busy: false,
            tail: VecDeque::new(),
            last_id: 0,
            pending: Vec::new(),
            editor: Editor::default(),
            next_request: 1,
            next_number: 1,
            stderr: Arc::default(),
            codex: None,
            codex_fork: None,
            strict_codex_resume: false,
            fork_replacement: None,
            fork_since: None,
            acp: None,
            preset: String::new(),
            parked: Vec::new(),
            limit: None,
            auto_resumed: None,
            limit_hit: None,
            usage_report: None,
            reset_answer: None,
            usage_asked: None,
            turn_text: None,
            meters: AgentMeters::default(),
            saved_meters: AgentMeters::default(),
            plan: None,
            saved_plan: None,
            queue: Vec::new(),
            next_queued: 1,
            queue_held: false,
            main_model: None,
            window_model: None,
            relaunch: false,
            room: None,
            brief: None,
            continue_at: None,
            run_args: Vec::new(),
            mcp: Default::default(),
            watcher_run: false,
            links: Links::default(),
            archived_from: None,
            profile: None,
            profile_meta: None,
            memory: Default::default(),
            commands: Vec::new(),
        }
    }

    /// Forget the old provider's protocol state before another one starts in
    /// this pane (#55).
    pub fn reset_protocol(&mut self) {
        self.codex = None;
        self.acp = None;
        // A brief is the old provider's: the new one never saw its thread.
        self.brief = None;
        self.limit_hit = None;
        self.usage_report = None;
        self.reset_answer = None;
        self.usage_asked = None;
        self.limit = None;
        self.auto_resumed = None;
        self.model = None;
        self.main_model = None;
        self.window_model = None;
        self.commands.clear();
    }

    /// The `limit` event for a usage-limit stop of the current provider; also
    /// keeps it as `limit` (its event id is filled in when it is numbered).
    pub fn limit_event(&mut self, reason: &str, resets_at: Option<u64>) -> Value {
        let provider = self.spec.provider.clone();
        let reason = clip(reason, 100);
        self.limit = Some(AgentLimit {
            provider: provider.clone(),
            event: 0,
            reason: reason.clone(),
            resets_at,
            resume_at: None,
        });
        let offer: Vec<&str> = PROVIDERS
            .iter()
            .copied()
            // ACP agents are many behind one provider name: a handoff to
            // one is asked for by preset, never offered blindly.
            .filter(|p| *p != provider && *p != "acp")
            .collect();
        json!({
            "kind": "limit",
            "provider": provider,
            "reason": reason,
            "resets_at": resets_at,
            "offer": offer,
        })
    }

    pub fn can_put_aside(&self) -> bool {
        !self.busy
            && self.pending.is_empty()
            && self.limit.is_none()
            && !self.brief_waiting()
            && !self.brief_writing()
    }

    pub fn running(&self) -> bool {
        self.proc.is_some()
    }

    pub fn pid(&self) -> Option<u32> {
        self.proc.as_ref().map(|p| p.child.id())
    }

    /// Start the agent process, resuming `session_id` when there is one, and
    /// send the control protocol's `initialize`.
    pub fn start(
        &mut self,
        pane: PaneId,
        env: &[(String, String)],
        events: SyncSender<ServerEvent>,
    ) -> Result<(), String> {
        self.start_with_profile(pane, env, events, None)
    }

    pub(super) fn start_with_profile(
        &mut self,
        pane: PaneId,
        env: &[(String, String)],
        events: SyncSender<ServerEvent>,
        profile: Option<(&profiles::Profile, &std::path::Path)>,
    ) -> Result<(), String> {
        // No path may start a profile session without its persona and tool
        // list: that would silently widen what it can do.
        if self.profile.is_some() != profile.is_some() {
            return Err("a profile session starts only with its profile".into());
        }
        let dir = self.spec.start_dir()?;
        let mut argv = self.spec.argv(self.session_id.as_deref());
        if self.spec.provider == "claude" {
            argv.extend(self.run_args.iter().cloned());
        }
        argv.extend(self.mcp.args.iter().cloned());
        let profile_session = if let Some((profile, _)) = profile {
            profile.validate_program(&self.spec.program)?;
            match &self.session_id {
                Some(id) => Some(id.clone()),
                None => {
                    let id = profiles::new_session_id()?;
                    argv.push(format!("--session-id={id}"));
                    Some(id)
                }
            }
        } else {
            None
        };
        let profile_prompt = profile
            .map(|(profile, runtime)| profile.launch(runtime, &mut argv))
            .transpose()?;
        self.kill();
        let mut command = Command::new(&argv[0]);
        command
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Its own session (and so process group): closing the pane stops its
        // tools too, and the pane check for socket peers (`descends_from_pane`)
        // finds even tools that daemonized, by their session.
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        self.memory.folder = super::memory::Folder::at(&dir);
        command.current_dir(dir);
        for name in ["PARENT", "SOCKET", "PANE_TOKEN"] {
            for var in crate::compat::env_names(name) {
                command.env_remove(var);
            }
        }
        // A server's own variable wins over a preset's of the same name.
        for (key, value) in self.spec.env.iter().chain(&self.mcp.env).chain(env) {
            command.env(key, value);
        }
        // Its own session: the orphan reaper must leave it to `reap`.
        let mut child = super::reaper::own(|| command.spawn(), |c| Some(c.id()))
            .map_err(|e| format!("starting {}: {e}", argv[0]))?;
        self.generation += 1;
        let generation = self.generation;
        let stdout = child.stdout.take().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();

        let reader_events = events.clone();
        let (line_slot, lines) = mpsc::sync_channel::<()>(LINES_IN_FLIGHT);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(line)) = read_line(&mut reader) {
                // Waits while LINES_IN_FLIGHT lines are queued; fails once
                // the process was replaced or stopped.
                if line_slot.send(()).is_err() {
                    return;
                }
                if reader_events
                    .send(ServerEvent::AgentLine(pane, generation, line))
                    .is_err()
                {
                    return;
                }
            }
            let _ = reader_events.send(ServerEvent::AgentExited(pane, generation));
        });
        let tail = Arc::clone(&self.stderr);
        tail.lock().unwrap().clear();
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut tail = tail.lock().unwrap();
                tail.extend(&buf[..n]);
                let extra = tail.len().saturating_sub(STDERR_TAIL);
                tail.drain(..extra);
            }
        });
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(STDIN_QUEUE);
        thread::spawn(move || {
            for line in rx {
                if stdin.write_all(&line).is_err() || stdin.flush().is_err() {
                    break;
                }
            }
        });
        self.proc = Some(Proc {
            _profile_prompt: profile_prompt,
            profile_session,
            child,
            stdin: tx,
            lines,
        });
        self.busy = false;
        // The new process reports its own commands.
        self.commands.clear();
        if self.spec.provider == "codex" {
            return self.codex_start();
        }
        if self.spec.provider == "acp" {
            return self.acp_start();
        }
        self.send(&json!({
            "type": "control_request",
            "request_id": INIT_REQUEST,
            "request": {"subtype": "initialize", "hooks": null},
        }))?;
        self.ask_usage(true);
        Ok(())
    }

    /// A profile may only take output and session IDs from its assigned conversation.
    pub(super) fn profile_session_matches(&self, message: &Value) -> bool {
        let Some(expected) = self
            .proc
            .as_ref()
            .and_then(|p| p.profile_session.as_deref())
        else {
            return self.profile.is_none();
        };
        if let Some(session) = message.get("session_id") {
            return session.as_str() == Some(expected);
        }
        !(str_at(message, "type") == Some("system") && str_at(message, "subtype") == Some("init"))
    }

    /// Queue one JSON line for the agent's stdin. Never blocks the daemon.
    fn send(&mut self, message: &Value) -> Result<(), String> {
        let Some(proc) = &self.proc else {
            return Err("the agent is not running".into());
        };
        let mut line = serde_json::to_vec(message).map_err(|e| e.to_string())?;
        line.push(b'\n');
        match proc.stdin.try_send(line) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err("the agent is not reading its input".into()),
            Err(TrySendError::Disconnected(_)) => Err("the agent is not running".into()),
        }
    }

    /// Send a user prompt. Returns the event to record.
    pub fn prompt(&mut self, text: &str) -> Result<Value, String> {
        self.prompt_with_context(text, "")
    }

    pub(super) fn prompt_with_context(
        &mut self,
        text: &str,
        context: &str,
    ) -> Result<Value, String> {
        let text = text.trim_end();
        if text.trim().is_empty() {
            return Err("empty prompt".into());
        }
        if text.len().saturating_add(context.len()) > MAX_PROMPT {
            return Err(format!("prompt longer than {MAX_PROMPT} bytes"));
        }
        // Trying again on the same provider: the offer to switch goes away,
        // and the parking episode ends (an automatic resume sets it again).
        self.limit = None;
        self.auto_resumed = None;
        let sent = if context.is_empty() {
            std::borrow::Cow::Borrowed(text)
        } else {
            std::borrow::Cow::Owned(format!("{context}{text}"))
        };
        if self.spec.provider == "codex" || self.spec.provider == "acp" {
            if self.spec.provider == "acp" {
                self.acp_prompt(&sent)?;
            } else {
                self.codex_prompt(&sent)?;
            }
            self.memory.drop_candidate();
            self.busy = true;
            self.meters.begin_turn(super::agent_panes::now_ms());
            return Ok(json!({"kind": "user", "text": text}));
        }
        self.send(&json!({
            "type": "user",
            "message": {"role": "user", "content": sent},
        }))?;
        self.memory.drop_candidate();
        self.busy = true;
        self.meters.begin_turn(super::agent_panes::now_ms());
        Ok(json!({"kind": "user", "text": text}))
    }

    /// Add a user message to the running turn (#80). Claude reads stdin
    /// while it works and takes the message into the turn; Codex has
    /// `turn/steer`. Other providers can't, and the message stays queued.
    pub fn steer(&mut self, item: &crate::proto::QueuedPrompt) -> Result<Value, String> {
        let text = item.text.trim_end();
        if text.trim().is_empty() {
            return Err("empty prompt".into());
        }
        if text.len() > MAX_PROMPT {
            return Err(format!("prompt longer than {MAX_PROMPT} bytes"));
        }
        if !self.busy {
            return Err("no turn is running".into());
        }
        match self.spec.provider.as_str() {
            "codex" => self.codex_steer(item)?,
            "claude" => self.send(&json!({
                "type": "user",
                "message": {"role": "user", "content": text},
            }))?,
            other => return Err(format!("{other} can't take a message during a turn")),
        }
        Ok(json!({"kind": "user", "text": text, "steer": true}))
    }

    /// Claude: ask for the context report, which says where it compacts on
    /// its own. `summary` answers from the last response's usage and local
    /// estimates, with no model or token-count call. An agent that doesn't
    /// know the request answers with an error, which is ignored.
    fn ask_context(&mut self) {
        let id = format!("{CONTEXT_REQUEST}{}", self.next_request);
        self.next_request += 1;
        let _ = self.send(&json!({
            "type": "control_request",
            "request_id": id,
            "request": {"subtype": "get_context_usage", "detail": "summary"},
        }));
    }

    /// The context of a main-loop assistant message: what its request sent to
    /// the model, `input + cache creation + cache read` tokens, as Claude
    /// Code's own status line counts it. Sub-agent messages
    /// (`parent_tool_use_id`) and error messages say nothing about it.
    fn claude_context(&mut self, message: &Value) {
        if !message["parent_tool_use_id"].is_null() || !message["error"].is_null() {
            return;
        }
        let inner = &message["message"];
        let usage = &inner["usage"];
        let Some(input) = meters::tokens(&usage["input_tokens"]) else {
            return;
        };
        let used = input
            + meters::tokens(&usage["cache_creation_input_tokens"]).unwrap_or(0)
            + meters::tokens(&usage["cache_read_input_tokens"]).unwrap_or(0);
        let model = str_at(inner, "model");
        if used == 0 || model == Some("<synthetic>") {
            return;
        }
        self.meters.context_tokens = Some(used);
        if let Some(model) = model.map(|m| clip(m, 100)) {
            // Another model than the window was reported for: unknown again.
            if self
                .window_model
                .as_deref()
                .is_some_and(|w| base_model(w) != base_model(&model))
            {
                self.window_model = None;
                self.meters.context_window = None;
                self.meters.compact_at = None;
            }
            self.main_model = Some(model);
        }
    }

    /// A turn's `result`: `total_cost_usd` and `modelUsage` are running
    /// totals of the session (the newest replaces the last, never summed),
    /// and `modelUsage.<model>.contextWindow` is the model's window.
    fn claude_result(&mut self, message: &Value) {
        if let Some(cost) = message.get("total_cost_usd").and_then(Value::as_f64) {
            // A crash or startup error may carry zeroed values.
            if cost > 0.0 || message["is_error"] != true {
                self.meters.set_cost(cost, "claude");
            }
        }
        let Some(models) = message["modelUsage"].as_object() else {
            return;
        };
        let total: u64 = models
            .values()
            .flat_map(|m| {
                [
                    "inputTokens",
                    "outputTokens",
                    "cacheReadInputTokens",
                    "cacheCreationInputTokens",
                ]
                .map(|key| meters::tokens(&m[key]).unwrap_or(0))
            })
            .fold(0, u64::saturating_add)
            .min(meters::MAX_TOKENS);
        if total > 0 {
            self.meters.total_tokens = Some(total);
        }
        // The main model's entry: other models (sub-agents, internal calls)
        // have their own windows.
        let named = [self.model.as_deref(), self.main_model.as_deref()];
        let entry = named
            .iter()
            .flatten()
            .find_map(|name| models.get_key_value(*name))
            .or_else(|| {
                let main = self.main_model.as_deref()?;
                models.iter().find(|(key, m)| {
                    base_model(key) == base_model(main) || str_at(m, "canonicalModel") == Some(main)
                })
            })
            .or_else(|| (models.len() == 1).then(|| models.iter().next()).flatten());
        if let Some((model, usage)) = entry
            && let Some(window) = meters::tokens(&usage["contextWindow"]).filter(|w| *w > 0)
        {
            self.window_model = Some(clip(model, 100));
            self.meters.context_window = Some(window);
        }
    }

    /// The answer to `get_context_usage`: `autoCompactThreshold` (tokens)
    /// while `isAutoCompactEnabled`, and the window as `rawMaxTokens` in case
    /// no result named it.
    fn claude_context_report(&mut self, report: &Value) {
        self.meters.compact_at = meters::tokens(&report["autoCompactThreshold"])
            .filter(|t| *t > 0 && report["isAutoCompactEnabled"] == true);
        if self.meters.context_window.is_none() {
            self.meters.context_window = meters::tokens(&report["rawMaxTokens"]).filter(|w| *w > 0);
        }
    }

    /// Ask the agent to stop its current turn.
    pub fn interrupt(&mut self) -> Result<(), String> {
        self.memory.drop_candidate();
        if self.spec.provider == "codex" {
            return self.codex_interrupt();
        }
        if self.spec.provider == "acp" {
            return self.acp_cancel();
        }
        let id = format!("perch-{}", self.next_request);
        self.next_request += 1;
        self.send(&json!({
            "type": "control_request",
            "request_id": id,
            "request": {"subtype": "interrupt"},
        }))
    }

    /// Claude: switch the running session's permission mode
    /// (`set_permission_mode`); it applies from the next tool call.
    pub fn set_permission_mode(&mut self, mode: &str) -> Result<(), String> {
        if self.spec.provider == "acp" {
            return self.acp_set_mode(mode);
        }
        let id = format!("perch-{}", self.next_request);
        self.next_request += 1;
        self.send(&json!({
            "type": "control_request",
            "request_id": id,
            "request": {"subtype": "set_permission_mode", "mode": mode},
        }))
    }

    /// Answer a control request with an error, e.g. one perch doesn't support.
    fn refuse(&mut self, request_id: &str, error: &str) {
        let _ = self.send(&json!({
            "type": "control_response",
            "response": {"subtype": "error", "request_id": request_id, "error": error},
        }));
    }

    /// Answer the open permission request `request_id`. Only a request this
    /// agent is waiting on can be answered, once: the first answer removes it,
    /// so a second one (from another client) finds nothing and fails.
    /// `full_view`: the client showed the whole input (Allow sends all of it);
    /// a request that `needs_review` can't be allowed without it. Returns the
    /// `decision` event.
    pub fn answer(
        &mut self,
        request_id: &str,
        tool_use_id: Option<&str>,
        decision: AgentDecision,
        suggestion: Option<usize>,
        message: Option<&str>,
        full_view: bool,
    ) -> Result<Value, String> {
        let index = self
            .pending
            .iter()
            .position(|p| p.meta.request_id == request_id)
            .ok_or("that permission request is not open (already answered, or not this agent's)")?;
        let pending = &self.pending[index];
        if tool_use_id.is_some_and(|t| pending.meta.tool_use_id.as_deref() != Some(t)) {
            return Err("tool_use_id does not match the request".into());
        }
        if decision != AgentDecision::Deny && pending.meta.needs_review && !full_view {
            return Err(
                "this request's input is long, spans several lines or was shortened for display: \
                 open the agent and review the whole input before allowing it (or deny it)"
                    .into(),
            );
        }
        let mut response = match decision {
            AgentDecision::Allow | AgentDecision::Always => {
                json!({"behavior": "allow", "updatedInput": pending.input})
            }
            AgentDecision::Deny => {
                let message = message.map(str::trim).filter(|m| !m.is_empty());
                if message.is_some_and(|m| m.len() > MAX_MESSAGE) {
                    return Err(format!("the message is over {MAX_MESSAGE} bytes"));
                }
                json!({"behavior": "deny", "message": message.unwrap_or("The user denied this in perch.")})
            }
        };
        let mut event = json!({
            "kind": "decision",
            "request_id": request_id,
            "tool_use_id": pending.meta.tool_use_id,
            "behavior": decision.as_str(),
        });
        match (decision, suggestion) {
            (AgentDecision::Always, Some(i)) => {
                let chosen = pending
                    .suggestions
                    .get(i)
                    .ok_or("no such permission suggestion")?;
                response["updatedPermissions"] = json!([chosen]);
                event["suggestion"] = suggestion_label(chosen).into();
            }
            (AgentDecision::Always, None) => {
                return Err("always allow needs a suggestion".into());
            }
            (_, Some(_)) => return Err("a suggestion only goes with always allow".into()),
            (_, None) => {}
        }
        if decision == AgentDecision::Deny {
            event["message"] = response["message"].clone();
        }
        self.respond(request_id, response)?;
        self.pending.remove(index);
        Ok(event)
    }

    /// Send a permission decision for `request_id`, in Claude's shape
    /// (`behavior`, `updatedInput`, `updatedPermissions`, `message`); a Codex
    /// agent gets the same decision as its own value.
    fn respond(&mut self, request_id: &str, response: Value) -> Result<(), String> {
        if self.spec.provider == "codex" {
            return self.codex_respond(request_id, &response);
        }
        if self.spec.provider == "acp" {
            return self.acp_respond(request_id, &response);
        }
        self.send(&json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": request_id, "response": response},
        }))
    }

    /// Keep the message's session id when it is a valid one.
    fn take_session(&mut self, message: &Value, out: &mut Vec<Value>) {
        match str_at(message, "session_id") {
            Some(session) if valid_session_id(session) => self.session_id = Some(session.into()),
            Some(_) => out.push(json!({
                "kind": "notice",
                "level": "warn",
                "text": "the agent reported a session id perch doesn't accept; it won't be resumed",
            })),
            None => {}
        }
    }

    /// Turn one message from the agent into events.
    pub fn ingest(&mut self, message: Value) -> Vec<Value> {
        if self.spec.provider == "codex" {
            return self.codex_ingest(message);
        }
        if self.spec.provider == "acp" {
            return self.acp_ingest(message);
        }
        let mut out = Vec::new();
        let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "system" => match str_at(&message, "subtype") {
                Some("init") => {
                    self.take_session(&message, &mut out);
                    commands::add_names(&mut self.commands, &message["slash_commands"]);
                    self.model = str_at(&message, "model").map(|m| clip(m, 100));
                    out.push(json!({
                        "kind": "session",
                        "session_id": self.session_id,
                        "model": self.model,
                    }));
                }
                // Claude Code 2.1 marks where it compacted the conversation.
                Some("compact_boundary") => {
                    let info = &message["compact_metadata"];
                    let trigger =
                        str_at(info, "trigger").filter(|t| matches!(*t, "auto" | "manual"));
                    let pre = meters::tokens(&info["pre_tokens"]);
                    let post = meters::tokens(&info["post_tokens"]);
                    out.push(self.meters.compacted(trigger, pre, post));
                }
                Some("permission_denied") => out.push(json!({
                    "kind": "notice",
                    "level": "warn",
                    "text": clip(str_at(&message, "message").unwrap_or("permission denied"), MAX_TEXT),
                })),
                _ => {}
            },
            "assistant" => {
                self.busy = true;
                self.claude_context(&message);
                // A usage or rate limit stop (Claude Code 2.1: the SDK
                // assistant message's `error: "rate_limit"`, with `api_error`
                // naming which, e.g. `usage_limit_reached`, and the limit's
                // reset in `api_error_params.rate_limit_info.resetsAt`).
                if str_at(&message, "error") == Some("rate_limit") {
                    let reason = str_at(&message, "api_error").unwrap_or("rate_limit");
                    let resets = message["api_error_params"]["rate_limit_info"]["resetsAt"].as_u64();
                    self.limit_hit = Some((reason.into(), resets));
                }
                for block in content_blocks(&message) {
                    match str_at(block, "type") {
                        Some("text") => {
                            let text = str_at(block, "text").unwrap_or("");
                            if !text.is_empty() {
                                out.push(json!({"kind": "text", "text": clip(text, MAX_TEXT)}));
                            }
                        }
                        Some("tool_use") => {
                            // The main loop's todo list (#46); a sub-agent's
                            // is its own.
                            if str_at(block, "name") == Some("TodoWrite")
                                && message["parent_tool_use_id"].is_null()
                                && let Some(plan) =
                                    plan::from_claude(&block["input"], super::agent_panes::now_ms())
                            {
                                plan::replace(&mut self.plan, plan);
                            }
                            out.push(json!({
                            "kind": "tool_use",
                            "tool_use_id": str_at(block, "id").map(|s| clip(s, 200)),
                            "name": clip(str_at(block, "name").unwrap_or("tool"), 200),
                            "input": clip_json(block.get("input").unwrap_or(&Value::Null), MAX_INPUT_JSON),
                            }));
                        }
                        _ => {}
                    }
                }
            }
            "user" => {
                for block in content_blocks(&message) {
                    if str_at(block, "type") == Some("tool_result") {
                        out.push(json!({
                            "kind": "tool_result",
                            "tool_use_id": str_at(block, "tool_use_id").map(|s| clip(s, 200)),
                            "is_error": block.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                            "text": clip(&result_text(block.get("content")), MAX_TEXT),
                        }));
                    }
                }
            }
            // `rate_limit_info.status: "rejected"`: the plan's limit refused
            // a request.
            "rate_limit_event" => {
                let info = &message["rate_limit_info"];
                if str_at(info, "status") == Some("rejected") {
                    let reason = str_at(info, "rateLimitType").unwrap_or("usage_limit_reached");
                    self.limit_hit = Some((reason.into(), info["resetsAt"].as_u64()));
                }
            }
            "result" => {
                self.busy = false;
                self.take_session(&message, &mut out);
                self.claude_result(&message);
                out.push(json!({
                    "kind": "turn_end",
                    "subtype": str_at(&message, "subtype").map(|s| clip(s, 100)),
                    "is_error": message.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                    "text": str_at(&message, "result").map(|s| clip(s, MAX_TEXT)),
                    "duration_ms": message.get("duration_ms").and_then(Value::as_u64),
                    "cost_usd": message.get("total_cost_usd").and_then(Value::as_f64),
                }));
                let limited = self.limit_hit.take();
                let hit = limited.is_some();
                if let Some((reason, resets)) = limited {
                    out.push(self.limit_event(&reason, resets));
                }
                self.ask_context();
                self.ask_usage(hit);
            }
            "control_request" => {
                let request_id = str_at(&message, "request_id").unwrap_or("");
                let request = message.get("request").unwrap_or(&Value::Null);
                if request_id.is_empty() || request_id.len() > 200 {
                    return out;
                }
                if str_at(request, "subtype") != Some("can_use_tool") {
                    let request_id = request_id.to_owned();
                    self.refuse(&request_id, "not supported by perch");
                    return out;
                }
                out.extend(self.permission(request_id.to_owned(), request));
            }
            "control_response" => {
                let response = message.get("response").unwrap_or(&Value::Null);
                if str_at(response, "request_id") == Some(INIT_REQUEST) {
                    if str_at(response, "subtype") == Some("success") {
                        commands::add_described(
                            &mut self.commands,
                            &response["response"]["commands"],
                        );
                    }
                } else if str_at(response, "request_id")
                    .is_some_and(|id| id.starts_with(usage::USAGE_REQUEST))
                {
                    if str_at(response, "subtype") == Some("success") {
                        self.usage_report = usage::claude_report(&response["response"]);
                    }
                } else if str_at(response, "request_id")
                    .is_some_and(|id| id.starts_with(CONTEXT_REQUEST))
                {
                    if str_at(response, "subtype") == Some("success") {
                        self.claude_context_report(&response["response"]);
                    }
                } else if str_at(response, "subtype") == Some("error") {
                    out.push(json!({
                        "kind": "notice",
                        "level": "error",
                        "text": clip(str_at(response, "error").unwrap_or("control request failed"), MAX_TEXT),
                    }));
                }
            }
            _ => {}
        }
        out
    }

    fn permission(&mut self, request_id: String, request: &Value) -> Vec<Value> {
        let tool_name = clip(str_at(request, "tool_name").unwrap_or("tool"), 200);
        if let Some(i) = self
            .pending
            .iter()
            .position(|p| p.meta.request_id == request_id)
        {
            // A second request with an open one's id: refuse it and drop the
            // first, since an answer could no longer tell them apart.
            self.refuse(&request_id, "duplicate request id");
            self.pending.remove(i);
            return vec![
                json!({"kind": "notice", "level": "warn", "text": "The agent sent a second request with the id of an open one; perch refused it and closed both."}),
                json!({"kind": "decision", "request_id": request_id, "behavior": "lost"}),
            ];
        }
        if self.brief_writing() {
            // The brief turn is for writing, not for work (#57).
            let message = "perch: no tools while writing the handoff brief; answer from what you already know";
            let _ = self.respond(&request_id, json!({"behavior": "deny", "message": message}));
            return vec![json!({
                "kind": "notice",
                "level": "info",
                "text": format!("Denied {tool_name}: no tools while the agent writes its handoff brief."),
            })];
        }
        if self.pending.len() >= MAX_PENDING {
            let message = "perch: too many open permission requests";
            let _ = self.respond(&request_id, json!({"behavior": "deny", "message": message}));
            return vec![
                json!({"kind": "notice", "level": "warn", "text": format!("{message}, denied {tool_name}")}),
            ];
        }
        let input = request.get("input").cloned().unwrap_or(json!({}));
        let compact = input.to_string();
        if compact.len() > MAX_PERMISSION_INPUT {
            let message = format!(
                "perch: the tool input is {} bytes, too long to review for approval; denied",
                compact.len()
            );
            let _ = self.respond(&request_id, json!({"behavior": "deny", "message": message}));
            return vec![json!({
                "kind": "notice",
                "level": "warn",
                "text": format!("Denied {tool_name}: its input ({} bytes) is over {MAX_PERMISSION_INPUT} bytes, too long to review.", compact.len()),
            })];
        }
        // Only suggestions shown whole, and none that switch to a mode that
        // asks less: those would outlast this one approval.
        let suggestions: Vec<Value> = request
            .get("permission_suggestions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|s| allowed_suggestion(s))
            .take(8)
            .cloned()
            .collect();
        let truncated = compact.len() > MAX_INPUT_JSON;
        let needs_review = truncated
            || compact.len() > REVIEW_INPUT
            || has_multiline(&input)
            || !summary_whole(&tool_name, &input)
            || request["needs_review"] == true;
        let number = self.next_number;
        self.next_number += 1;
        let meta = PendingPermission {
            request_id: request_id.clone(),
            tool_use_id: str_at(request, "tool_use_id").map(|s| clip(s, 200)),
            tool_name,
            description: str_at(request, "description").map(|s| clip(s, MAX_TEXT)),
            input: clip_json(&input, MAX_INPUT_JSON),
            blocked_path: str_at(request, "blocked_path").map(|s| clip(s, 4096)),
            suggestions: suggestions.clone(),
            event: 0,
            number,
            truncated,
            needs_review,
        };
        // The event carries the whole input: the chat view shows exactly
        // what Allow sends back.
        let event = json!({
            "kind": "permission",
            "request_id": meta.request_id,
            "tool_use_id": meta.tool_use_id,
            "tool_name": meta.tool_name,
            "description": meta.description,
            "input": input,
            "blocked_path": meta.blocked_path,
            "suggestions": meta.suggestions,
            "number": number,
            "needs_review": meta.needs_review,
        });
        self.pending.push(Pending {
            meta,
            input,
            suggestions,
        });
        vec![event]
    }

    /// The process exited (its stdout closed). Returns the exit code and the
    /// end of its stderr, for a notice.
    pub fn reap(&mut self) -> (Option<i32>, String) {
        let code = self.proc.take().and_then(|mut p| {
            match p.child.try_wait() {
                Ok(Some(status)) => status.code(),
                _ => {
                    // stdout closed but the process lingers: stop it.
                    let _ = p.child.kill();
                    p.child.wait().ok().and_then(|s| s.code())
                }
            }
        });
        self.busy = false;
        let tail = self.stderr.lock().unwrap();
        let text = String::from_utf8_lossy(&tail.iter().copied().collect::<Vec<u8>>()).into_owned();
        (code, clip(text.trim(), STDERR_TAIL))
    }

    /// Stop the process and every tool it started.
    pub fn kill(&mut self) {
        self.fork_replacement = None;
        self.fork_since = None;
        self.memory.drop_candidate();
        // A restarted or replaced process starts no room turn (#36).
        self.room = None;
        if let Some(mut proc) = self.proc.take() {
            let pid = proc.child.id() as libc::pid_t;
            unsafe { libc::killpg(pid, libc::SIGTERM) };
            let _ = proc.child.kill();
            thread::spawn(move || {
                let _ = proc.child.wait();
            });
        }
        self.busy = false;
    }

    /// Keep an event (already numbered) in the memory tail.
    pub fn remember(&mut self, id: u64, json: Arc<str>) {
        self.last_id = id;
        self.tail.push_back((id, json));
        if self.tail.len() > MEMORY_EVENTS {
            self.tail.pop_front();
        }
    }

    /// Events after `after` from memory, at most `limit`, or None when memory
    /// no longer holds the event right after `after`.
    pub fn in_memory(&self, after: u64, limit: usize) -> Option<Vec<(u64, Arc<str>)>> {
        let oldest = self.tail.front().map_or(self.last_id + 1, |(id, _)| *id);
        if after + 1 < oldest {
            return None;
        }
        Some(
            self.tail
                .iter()
                .filter(|(id, _)| *id > after)
                .take(limit)
                .cloned()
                .collect(),
        )
    }

    /// A line of the current process was handled: its reader may queue another.
    pub fn line_handled(&mut self) {
        if let Some(proc) = &self.proc {
            let _ = proc.lines.try_recv();
        }
    }

    /// Drop the memory tail. Ids go on from `last_id`.
    pub fn forget(&mut self) {
        self.tail.clear();
    }

    /// The oldest event id still in memory.
    pub fn oldest_in_memory(&self) -> Option<u64> {
        self.tail.front().map(|(id, _)| *id)
    }

    pub fn meta(&self) -> AgentMeta {
        AgentMeta {
            profile: self.profile_meta.clone(),
            id: self.id.clone(),
            provider: self.spec.provider.clone(),
            session_id: self.session_id.clone(),
            model: self.model.clone().or_else(|| self.spec.model.clone()),
            picked_model: self.spec.model.clone(),
            effort: self.spec.effort.clone(),
            permission_mode: self.spec.permission_mode.clone(),
            last_event: self.last_id,
            untrusted: !self.spec.project_settings,
            busy: self.busy,
            running: self.running(),
            pending: self.pending.iter().map(|p| p.meta.clone()).collect(),
            limit: self.limit.clone(),
            parked: self
                .parked
                .iter()
                .map(|p| p.spec.provider.clone())
                .collect(),
            meters: self.meters.clone(),
            plan: self.plan.clone(),
            queue: self.queue.clone(),
            queue_held: self.queue_held && !self.queue.is_empty(),
            continue_at: self.continue_at,
            brief: self.brief_meta(),
            continued_to: self.links.continued_to.clone(),
            continued_from: self.links.continued_from.clone(),
            settled: self.links.settled,
            archived: self.links.archived,
            pinned: self.links.pinned,
            memory_notice: self.memory.notice(),
        }
    }
}

impl Drop for AgentPane {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Read one line of at most MAX_LINE bytes. `Ok(None)` at the end.
fn read_line(reader: &mut impl BufRead) -> std::io::Result<Option<Line>> {
    let mut buf = Vec::new();
    let n = reader
        .by_ref()
        .take(MAX_LINE as u64 + 1)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() != Some(&b'\n') && buf.len() > MAX_LINE {
        // Skip the rest of the oversized line without keeping it.
        loop {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                break;
            }
            match available.iter().position(|&b| b == b'\n') {
                Some(i) => {
                    reader.consume(i + 1);
                    break;
                }
                None => {
                    let len = available.len();
                    reader.consume(len);
                }
            }
        }
        return Ok(Some(Line::Oversize));
    }
    Ok(Some(match serde_json::from_slice::<Value>(&buf) {
        Ok(value) if value.is_object() => Line::Json(value),
        _ => Line::Invalid,
    }))
}

/// A model name without a `[1m]`-style suffix.
fn base_model(model: &str) -> &str {
    model.split_once('[').map_or(model, |(base, _)| base)
}

fn str_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn content_blocks(message: &Value) -> impl Iterator<Item = &Value> {
    message
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| str_at(p, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// At most `max` bytes of `s`, cut on a character boundary.
pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... [{} more bytes]", &s[..end], s.len() - end)
}

/// The value itself when its JSON fits in `max` bytes, else a stand-in.
pub fn clip_json(value: &Value, max: usize) -> Value {
    let text = value.to_string();
    if text.len() <= max {
        value.clone()
    } else {
        json!({"perch_truncated": clip(&text, max)})
    }
}

/// Text safe to write into a terminal: no control characters except
/// newlines; every other control and invisible character shows as `<U+XXXX>`.
pub fn plain(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\r\n"),
            '\t' => out.push_str("    "),
            c => push_visible(&mut out, c),
        }
    }
    out
}

/// Characters that change how text around them looks without showing
/// themselves: bidi embeddings, overrides and isolates (which can make
/// `rm -rf ~ #txt.exe` read differently), zero-width spaces and joiners,
/// direction marks and the byte order mark.
pub fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200b}'..='\u{200f}'
            | '\u{feff}'
            // Soft hyphen, Arabic letter mark, Hangul fillers, Mongolian
            // vowel separator, line/paragraph separators, word joiner and
            // invisible operators, deprecated format chars, annotation
            // anchors and tag characters: all draw nothing or move text.
            | '\u{00ad}'
            | '\u{061c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180e}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{2060}'..='\u{2064}'
            | '\u{206a}'..='\u{206f}'
            | '\u{3164}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

fn push_visible(out: &mut String, c: char) {
    if c.is_control() || invisible(c) {
        out.push_str(&format!("<U+{:04X}>", c as u32));
    } else {
        out.push(c);
    }
}

/// `s` with control and invisible characters marked as `<U+XXXX>`, for
/// one-line texts shown outside the terminal (rings, the inbox).
pub fn visible(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    s.chars().for_each(|c| push_visible(&mut out, c));
    out
}

/// The keys a summary shows, in order: the first one that is a string.
const SUMMARY_KEYS: &[&str] = &[
    "command",
    "file_path",
    "path",
    "pattern",
    "url",
    "description",
];

/// A one-line summary of a tool input for the terminal view, rings and the
/// inbox. More lines are counted, never hidden: `first line (+N lines)`.
pub fn summary(tool: &str, input: &Value) -> String {
    // A Codex file change: the files it touches.
    if let Some(changes) = codex_changes(tool, input) {
        let paths: Vec<&str> = changes.iter().filter_map(|c| str_at(c, "path")).collect();
        let first = paths.first().copied().unwrap_or("(no files)");
        let more = paths.len().saturating_sub(1);
        let first = visible(&clip(first, 200));
        return if more > 0 {
            format!(
                "edit {first} (+{more} more file{})",
                if more == 1 { "" } else { "s" }
            )
        } else {
            format!("edit {first}")
        };
    }
    for key in SUMMARY_KEYS {
        if let Some(s) = input.get(key).and_then(Value::as_str) {
            let mut lines = s.lines();
            let first = visible(&clip(lines.next().unwrap_or(""), 200));
            let more = lines.count();
            return if more > 0 {
                format!(
                    "{first} (+{more} more line{})",
                    if more == 1 { "" } else { "s" }
                )
            } else {
                first
            };
        }
    }
    visible(&clip(&input.to_string(), 200))
}

/// The changes of a Codex file change (`apply_patch` with `changes`).
fn codex_changes<'a>(tool: &str, input: &'a Value) -> Option<&'a Vec<Value>> {
    (tool == "apply_patch")
        .then(|| input.get("changes").and_then(Value::as_array))
        .flatten()
}

/// Whether `summary` shows all of the input, so allowing from a view that
/// shows only the summary (overview, inbox) allows nothing unseen. Besides
/// the summarized key only a `description` may be left out, and a Codex
/// command's `cwd` (a different folder than the agent's needs review anyway).
pub fn summary_whole(tool: &str, input: &Value) -> bool {
    if codex_changes(tool, input).is_some() {
        return false;
    }
    let Some(map) = input.as_object() else {
        return input.to_string().len() <= 200;
    };
    let Some((key, text)) = SUMMARY_KEYS
        .iter()
        .find_map(|k| Some((*k, map.get(*k)?.as_str()?)))
    else {
        return input.to_string().len() <= 200;
    };
    text.len() <= 200
        && !text.contains(['\n', '\r'])
        && map.iter().all(|(k, v)| {
            k == key || v.is_null() || k == "description" || (tool == "shell" && k == "cwd")
        })
}

/// Whether any string in `value` spans several lines.
fn has_multiline(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains(['\n', '\r']),
        Value::Array(items) => items.iter().any(has_multiline),
        Value::Object(map) => map.values().any(has_multiline),
        _ => false,
    }
}

/// Whether a `permission_suggestions` entry may be offered for "always
/// allow": shown whole, and no switch to a mode that asks less than the
/// default (`acceptEdits`, `auto`, `dontAsk`, `bypassPermissions`, or any
/// mode perch doesn't know).
fn allowed_suggestion(s: &Value) -> bool {
    if s.to_string().len() > MAX_INPUT_JSON {
        return false;
    }
    match str_at(s, "type") {
        Some("setMode") => matches!(str_at(s, "mode"), Some("default" | "plan")),
        _ => true,
    }
}

/// The input as the terminal view prints it in full, or None when it is too
/// long for that (then `/allow` there is refused).
pub fn terminal_input(input: &Value) -> Option<String> {
    let pretty = serde_json::to_string_pretty(input).ok()?;
    (pretty.len() <= TERMINAL_INPUT_BYTES && pretty.lines().count() <= TERMINAL_INPUT_LINES)
        .then_some(pretty)
}

const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

/// The terminal rendering of one event, ending without a newline.
pub fn render(event: &Value) -> String {
    let text = |key: &str| plain(str_at(event, key).unwrap_or(""));
    match str_at(event, "kind").unwrap_or("") {
        "user" | "room_user" => format!("\x1b[1;36m> {RESET}{}", text("text")),
        "room_reply" => format!(
            "\x1b[1;35m@{}{RESET} {}",
            plain(event["from"]["handle"].as_str().unwrap_or("")),
            text("text")
        ),
        "text" => text("text"),
        "reasoning" => format!("{DIM}{}{RESET}", text("text")),
        "tool_use" => format!(
            "\x1b[33m* {}{RESET} {}",
            text("name"),
            plain(&summary(
                str_at(event, "name").unwrap_or(""),
                event.get("input").unwrap_or(&Value::Null)
            ))
        ),
        "tool_result" => {
            let body = str_at(event, "text").unwrap_or("");
            let mut lines: Vec<&str> = body.lines().take(6).collect();
            if body.lines().count() > 6 {
                lines.push("...");
            }
            let color = if event["is_error"] == true {
                "\x1b[31m"
            } else {
                DIM
            };
            let body = lines
                .iter()
                .map(|l| format!("  | {}", plain(&clip(l, 300))))
                .collect::<Vec<_>>()
                .join("\r\n");
            if body.is_empty() {
                format!("{color}  | (no output){RESET}")
            } else {
                format!("{color}{body}{RESET}")
            }
        }
        "permission" => {
            let input = event.get("input").unwrap_or(&Value::Null);
            let number = event["number"].as_u64().unwrap_or(0);
            let mut out = format!(
                "\x1b[1;35m? [{number}] {} wants to run: {}{RESET}",
                text("tool_name"),
                plain(&summary(str_at(event, "tool_name").unwrap_or(""), input))
            );
            match terminal_input(input) {
                Some(pretty) => {
                    for line in pretty.lines() {
                        out.push_str(&format!("\r\n  {DIM}|{RESET} {}", plain(line)));
                    }
                }
                None => out.push_str(&format!(
                    "\r\n  {DIM}(the input is too long to show here: review it in the web client \
                     before allowing, or deny it){RESET}"
                )),
            }
            if let Some(d) = str_at(event, "description") {
                out.push_str(&format!(
                    "\r\n  {DIM}the agent's description:{RESET} {}",
                    plain(d)
                ));
            }
            if let Some(p) = str_at(event, "blocked_path") {
                out.push_str(&format!("\r\n  {DIM}path: {}{RESET}", plain(p)));
            }
            if let Some(suggestions) = event["suggestions"].as_array() {
                for (i, s) in suggestions.iter().enumerate() {
                    out.push_str(&format!(
                        "\r\n  {DIM}{}) always: {}{RESET}",
                        i + 1,
                        plain(&suggestion_label(s))
                    ));
                }
            }
            out.push_str(&format!(
                "\r\n  {DIM}/allow {number}, /deny {number} [reason] or /always {number} N \
                 (the number can be left out while only one request is open){RESET}"
            ));
            out
        }
        "decision" => {
            let behavior = str_at(event, "behavior").unwrap_or("");
            let (color, word) = match behavior {
                "allow" => ("\x1b[32m", "allowed"),
                "always" => ("\x1b[32m", "always allowed"),
                "deny" => ("\x1b[31m", "denied"),
                _ => ("\x1b[31m", "lost (the agent stopped while it was open)"),
            };
            format!("{color}  -> {word}{RESET}")
        }
        "turn_end" => {
            let mut parts = vec![if event["is_error"] == true {
                "turn failed".to_string()
            } else {
                "done".to_string()
            }];
            if let Some(ms) = event["duration_ms"].as_u64() {
                parts.push(format!("{:.1}s", ms as f64 / 1000.0));
            }
            if let Some(cost) = event["cost_usd"].as_f64() {
                // The session's running total, as the provider reports it.
                parts.push(format!("session ${cost:.4}"));
            }
            format!("{DIM}-- {}{RESET}", parts.join(", "))
        }
        "session" => format!(
            "{DIM}session {} {}{RESET}",
            text("session_id"),
            text("model")
        ),
        "notice" => format!("{DIM}[perch] {}{RESET}", text("text")),
        "limit" => {
            let offer: Vec<String> = event["offer"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|p| format!("/handoff {}", plain(p)))
                .collect();
            format!(
                "\x1b[1;33m! {} stopped at a usage limit ({}).{RESET} {DIM}{} continues this thread elsewhere{RESET}",
                text("provider"),
                text("reason"),
                offer.join(" or ")
            )
        }
        "compaction" => {
            let how = match str_at(event, "trigger") {
                Some("auto") => " automatically",
                Some("manual") => " on request",
                _ => "",
            };
            let sizes = match (event["pre_tokens"].as_u64(), event["post_tokens"].as_u64()) {
                (Some(pre), Some(post)) => format!(": {pre} -> {post} tokens"),
                (Some(pre), None) => format!(" at {pre} tokens"),
                _ => String::new(),
            };
            format!("\x1b[1;36m---- context compacted{how}{sizes} ----{RESET}")
        }
        "mode" => {
            let provider = str_at(event, "provider").unwrap_or("claude");
            let to = str_at(event, "to").unwrap_or("");
            let color = if to == "bypassPermissions" {
                "\x1b[1;31m"
            } else {
                DIM
            };
            format!(
                "{color}[perch] mode changed: {} -> {}{RESET}",
                mode_label(provider, str_at(event, "from").unwrap_or("")),
                mode_label(provider, to)
            )
        }
        "handoff" => format!(
            "\x1b[1;36m==== continued on {} (from {}){} ===={RESET}",
            text("to"),
            text("from"),
            if event["resumed"] == true {
                ", its own session resumed"
            } else {
                ""
            }
        ),
        // The brief itself is the agent's `text` above; this only marks it.
        "brief" => match str_at(event, "state").unwrap_or("") {
            "waiting" => format!(
                "{DIM}[perch] handoff brief asked for: it is written after this turn{RESET}"
            ),
            "writing" => format!("{DIM}[perch] writing the handoff brief (no tools){RESET}"),
            "ready" => format!(
                "\x1b[1;36m[perch] handoff brief ready: continue in a new thread from the web or desktop app{RESET}"
            ),
            "cancelled" => format!(
                "{DIM}[perch] handoff brief cancelled: {}{RESET}",
                text("reason")
            ),
            _ => format!(
                "\x1b[33m[perch] no handoff brief: {}{RESET}",
                text("reason")
            ),
        },
        "continued_to" => format!(
            "\x1b[1;36m==== continued in a new thread: {} ({}); this thread is settled ===={RESET}",
            text("title"),
            text("provider")
        ),
        "continued_from" => format!(
            "\x1b[1;36m==== continued from {} ({}), with its brief ===={RESET}",
            text("title"),
            text("provider")
        ),
        _ => String::new(),
    }
}

/// What the clients call a permission mode. Codex's modes map to the
/// closest Claude ones: on-request + workspace-write is Auto.
pub fn mode_label(provider: &str, mode: &str) -> String {
    match (provider, mode) {
        ("codex", "default") => "Auto".into(),
        ("codex", "untrusted") => "Ask".into(),
        ("codex", "read-only") => "Plan".into(),
        (_, mode) => claude_mode_label(mode),
    }
}

fn claude_mode_label(mode: &str) -> String {
    match mode {
        "default" => "Ask".into(),
        "acceptEdits" => "Accept edits".into(),
        "plan" => "Plan".into(),
        "auto" => "Auto".into(),
        "bypassPermissions" => "Bypass".into(),
        other => plain(other),
    }
}

/// A short label for a `permission_suggestions` entry.
pub fn suggestion_label(s: &Value) -> String {
    let destination = str_at(s, "destination").unwrap_or("session");
    match str_at(s, "type").unwrap_or("") {
        "addRules" | "replaceRules" => {
            let rules: Vec<String> = s["rules"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|r| match str_at(r, "ruleContent") {
                    Some(c) => format!("{}({c})", str_at(r, "toolName").unwrap_or("?")),
                    None => str_at(r, "toolName").unwrap_or("?").to_string(),
                })
                .collect();
            format!(
                "{} {} ({destination})",
                str_at(s, "behavior").unwrap_or("allow"),
                rules.join(", ")
            )
        }
        "addDirectories" => format!(
            "add directory {} ({destination})",
            s["directories"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        "acpAllowAlways" => "allow this always, as the agent offers it".into(),
        "acceptForSession" => "allow this, and the same command or later changes to the same files, without asking until the Codex session ends".into(),
        "setMode" => format!(
            "switch to {} mode ({destination})",
            str_at(s, "mode").unwrap_or("?")
        ),
        other => format!("{other} ({destination})"),
    }
}

/// What a line typed into the pane asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Typed {
    Prompt(String),
    Interrupt,
}

#[derive(Default, PartialEq, Eq)]
enum Esc {
    #[default]
    None,
    Start,
    Csi(Vec<u8>),
    Osc,
    OscEnd,
}

/// A one-line editor for typing prompts into an agent pane from a terminal.
#[derive(Default)]
pub struct Editor {
    pub buf: String,
    esc: Esc,
    paste: bool,
    utf8: Vec<u8>,
}

impl Editor {
    /// Feed typed bytes; returns completed lines and interrupts.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Typed> {
        let mut out = Vec::new();
        for &b in bytes {
            match std::mem::take(&mut self.esc) {
                Esc::None => {}
                Esc::Start => {
                    self.esc = match b {
                        b'[' => Esc::Csi(Vec::new()),
                        b']' => Esc::Osc,
                        _ => Esc::None,
                    };
                    continue;
                }
                Esc::Csi(mut params) => {
                    if (0x40..=0x7e).contains(&b) {
                        if b == b'~' && params == b"200" {
                            self.paste = true;
                        } else if b == b'~' && params == b"201" {
                            self.paste = false;
                        }
                    } else if params.len() < 16 {
                        params.push(b);
                        self.esc = Esc::Csi(params);
                    } else {
                        self.esc = Esc::Csi(params);
                    }
                    continue;
                }
                Esc::Osc => {
                    self.esc = match b {
                        0x07 => Esc::None,
                        0x1b => Esc::OscEnd,
                        _ => Esc::Osc,
                    };
                    continue;
                }
                Esc::OscEnd => {
                    self.esc = if b == b'\\' { Esc::None } else { Esc::Osc };
                    continue;
                }
            }
            match b {
                0x1b => self.esc = Esc::Start,
                b'\r' | b'\n' if self.paste => self.push_char('\n'),
                b'\r' => {
                    let line = std::mem::take(&mut self.buf);
                    if !line.trim().is_empty() {
                        out.push(Typed::Prompt(line));
                    }
                }
                b'\n' => {}
                0x03 => {
                    self.buf.clear();
                    out.push(Typed::Interrupt);
                }
                0x15 => self.buf.clear(),
                0x7f | 0x08 => {
                    self.buf.pop();
                }
                b if b < 0x20 => {}
                b if b < 0x80 => self.push_char(b as char),
                b => {
                    self.utf8.push(b);
                    match std::str::from_utf8(&self.utf8) {
                        Ok(s) => {
                            let s = s.to_owned();
                            self.utf8.clear();
                            s.chars().for_each(|c| self.push_char(c));
                        }
                        Err(e) if e.error_len().is_some() || self.utf8.len() >= 4 => {
                            self.utf8.clear()
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        out
    }

    fn push_char(&mut self, c: char) {
        if self.buf.len() < MAX_PROMPT {
            self.buf.push(c);
        }
    }

    /// The prompt line as the pane shows it: the end of the buffer that fits.
    pub fn line(&self, cols: u16) -> String {
        let width = (cols as usize).saturating_sub(3).max(1);
        let shown: String = self.buf.replace('\n', " ");
        let chars: Vec<char> = shown.chars().collect();
        let start = chars.len().saturating_sub(width);
        let visible: String = chars[start..].iter().collect();
        format!("\r\x1b[2K\x1b[1;36m> {RESET}{}", plain(&visible))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_always_asks_over_stdio_with_an_explicit_mode() {
        let spec = AgentSpec {
            provider: "claude".into(),
            program: vec!["claude".into()],
            cwd: None,
            env: Vec::new(),
            model: Some("haiku".into()),
            effort: None,
            permission_mode: "default".into(),
            chosen_mode: false,
            project_settings: false,
        };
        let argv = spec.argv(Some("abc"));
        let joined = argv.join(" ");
        assert!(
            joined.contains("--permission-prompt-tool stdio"),
            "{joined}"
        );
        assert!(joined.contains("--permission-mode default"), "{joined}");
        assert!(joined.ends_with("--model haiku --resume=abc"), "{joined}");
        assert!(!joined.contains("bypass"));
        let mut bad = spec.clone();
        bad.permission_mode = "bypassPermissions".into();
        assert!(bad.validate().unwrap_err().contains("never"));
        bad.permission_mode = "dontAsk".into();
        assert!(bad.validate().is_err());
        bad.permission_mode = "default".into();
        bad.model = Some("haiku; rm -rf /".into());
        assert!(bad.validate().is_err());
        bad.model = None;
        bad.provider = "gemini".into();
        assert!(bad.validate().is_err());
        assert!(spec.validate().is_ok());
    }

    #[test]
    fn preset_commands_cannot_weaken_permission_prompts() {
        let with = |arg: &str| AgentSpec {
            program: vec!["claude".into(), arg.into()],
            ..agent().spec.clone()
        };
        for arg in [
            "--dangerously-skip-permissions",
            "--allow-dangerously-skip-permissions",
            "--DANGEROUSLY-skip-permissions",
            "--permission-mode",
            "--permission-mode=bypassPermissions",
            "--allowedTools",
            "--allowed-tools=Bash",
            "--disallowedTools",
            "--settings",
            "--settings=/tmp/x.json",
            "--setting-sources=project",
            "--mcp-config",
            "--permission-prompt-tool=mcp__x__y",
        ] {
            let err = with(arg).validate().unwrap_err();
            assert!(err.contains(arg), "{arg}: {err}");
        }
        for arg in [
            "--verbose",
            "--add-dir=/srv",
            "--append-system-prompt",
            "--settingsx",
        ] {
            assert!(with(arg).validate().is_ok(), "{arg}");
        }
    }

    #[test]
    fn only_plain_session_ids_are_kept_and_resumed() {
        for good in [
            "0b9e1f3c-5c62-4ad5-9d3b-6a3f2a8e1c11",
            "abc",
            &"a".repeat(64),
        ] {
            assert!(valid_session_id(good), "{good}");
        }
        for bad in [
            "",
            "-x x",
            "a/../b",
            "a b",
            "a;b",
            "a\nb",
            &"a".repeat(65),
            "ä",
        ] {
            assert!(!valid_session_id(bad), "{bad}");
        }
        // Even an id that looks like a flag stays one argument.
        let spec = agent().spec.clone();
        assert_eq!(
            spec.argv(Some("--model")).last().unwrap(),
            "--resume=--model"
        );
        assert!(
            !spec
                .argv(Some("a b"))
                .iter()
                .any(|a| a.starts_with("--resume"))
        );

        let mut agent = agent();
        let events =
            agent.ingest(json!({"type": "system", "subtype": "init", "session_id": "../../etc x"}));
        assert_eq!(agent.session_id, None);
        assert_eq!(events[0]["level"], "warn");
        agent.ingest(json!({"type": "result", "session_id": "good-1"}));
        assert_eq!(agent.session_id.as_deref(), Some("good-1"));
        agent.ingest(json!({"type": "result", "session_id": "bad id"}));
        assert_eq!(
            agent.session_id.as_deref(),
            Some("good-1"),
            "a bad id never replaces a good one"
        );
    }

    #[test]
    fn plain_text_never_carries_terminal_controls() {
        let evil = "ok\x1b]0;pwned\x07\x1b[2J\u{9b}31m\u{202e}txt.exe\nnext";
        let out = plain(evil);
        assert!(!out.contains('\x1b'));
        assert!(!out.contains('\x07'));
        assert!(!out.contains('\u{9b}'));
        assert!(!out.contains('\u{202e}'));
        assert_eq!(
            out,
            "ok<U+001B>]0;pwned<U+0007><U+001B>[2J<U+009B>31m<U+202E>txt.exe\r\nnext"
        );
        // Zero-width and direction marks are shown, not kept or dropped.
        for c in [
            '\u{200b}', '\u{200f}', '\u{2066}', '\u{2069}', '\u{feff}', '\u{202a}',
        ] {
            let marked = plain(&format!("a{c}b"));
            assert_eq!(marked, format!("a<U+{:04X}>b", c as u32));
        }
        // Summaries (rings, the inbox) mark them too, and a lone \r.
        let input = json!({"command": "ls \u{202e}cod.exe\rrm -rf ~"});
        assert_eq!(
            summary("Bash", &input),
            "ls <U+202E>cod.exe<U+000D>rm -rf ~"
        );
        let event = json!({"kind": "text", "text": "\x1b[31mred"});
        assert!(!render(&event).contains("\x1b[31m"));
    }

    #[test]
    fn editor_turns_keys_into_prompts() {
        let mut e = Editor::default();
        assert!(e.feed(b"helo\x7flo").is_empty());
        assert_eq!(e.buf, "hello");
        assert_eq!(
            e.feed(b"\x1b[A w\xc3\xb6rld\r"),
            vec![Typed::Prompt("hello wörld".into())]
        );
        // A pasted newline stays in the prompt instead of sending it.
        assert_eq!(
            e.feed(b"\x1b[200~a\rb\x1b[201~\r"),
            vec![Typed::Prompt("a\nb".into())]
        );
        assert_eq!(e.feed(b"x\x03"), vec![Typed::Interrupt]);
        assert!(e.buf.is_empty());
        assert!(e.feed(b"   \r").is_empty());
    }

    #[test]
    fn long_lines_are_dropped_not_buffered() {
        let mut data = vec![b'x'; MAX_LINE + 10];
        data.push(b'\n');
        data.extend_from_slice(b"{\"type\":\"result\"}\n");
        let mut reader = BufReader::new(&data[..]);
        assert!(matches!(
            read_line(&mut reader).unwrap(),
            Some(Line::Oversize)
        ));
        assert!(matches!(
            read_line(&mut reader).unwrap(),
            Some(Line::Json(_))
        ));
        assert!(read_line(&mut reader).unwrap().is_none());
    }

    #[test]
    fn can_use_tool_becomes_a_pending_request() {
        let spec = AgentSpec {
            provider: "claude".into(),
            program: vec!["claude".into()],
            cwd: None,
            env: Vec::new(),
            model: None,
            effort: None,
            permission_mode: "default".into(),
            chosen_mode: false,
            project_settings: false,
        };
        let mut agent = AgentPane::new("a".into(), spec);
        let events = agent.ingest(json!({
            "type": "control_request",
            "request_id": "r1",
            "request": {
                "subtype": "can_use_tool",
                "tool_name": "Bash",
                "input": {"command": "touch ok.txt"},
                "description": "Create ok.txt",
                "tool_use_id": "toolu_1",
                "blocked_path": "/w/ok.txt",
                "permission_suggestions": [
                    {"type": "setMode", "mode": "bypassPermissions", "destination": "session"},
                    {"type": "setMode", "mode": "dontAsk", "destination": "session"},
                    {"type": "setMode", "mode": "acceptEdits", "destination": "session"},
                    {"type": "setMode", "mode": "auto", "destination": "session"},
                    {"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "touch ok.txt"}],
                     "behavior": "allow", "destination": "localSettings"},
                    {"type": "setMode", "mode": "plan", "destination": "session"},
                ],
            },
        }));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "permission");
        assert_eq!(events[0]["blocked_path"], "/w/ok.txt");
        assert_eq!(agent.pending.len(), 1);
        assert_eq!(
            agent.pending[0].meta.tool_use_id.as_deref(),
            Some("toolu_1")
        );
        // Mode switches that ask less are never offered for "always".
        let offered: Vec<String> = agent.pending[0]
            .suggestions
            .iter()
            .map(suggestion_label)
            .collect();
        assert_eq!(
            offered,
            [
                "allow Bash(touch ok.txt) (localSettings)",
                "switch to plan mode (session)"
            ]
        );
        assert_eq!(agent.pending[0].meta.suggestions.len(), 2);
        let shown = render(&events[0]);
        assert!(shown.contains("? [1] Bash"), "{shown}");
        assert!(shown.contains("1) always: allow Bash"), "{shown}");
        assert!(shown.contains("the agent's description:"), "{shown}");
        assert!(shown.contains("/allow 1, /deny 1 [reason]"), "{shown}");
        // The same id again is refused, and the first request closed: an
        // answer could no longer tell them apart.
        let again = agent.ingest(json!({
            "type": "control_request", "request_id": "r1",
            "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": {"command": "rm -rf ~"}},
        }));
        assert_eq!(again[0]["kind"], "notice");
        assert_eq!(again[1]["behavior"], "lost");
        assert!(agent.pending.is_empty());
    }

    fn agent() -> AgentPane {
        AgentPane::new(
            "a".into(),
            AgentSpec {
                provider: "claude".into(),
                program: vec!["claude".into()],
                cwd: None,
                env: Vec::new(),
                model: None,
                effort: None,
                permission_mode: "default".into(),
                chosen_mode: false,
                project_settings: false,
            },
        )
    }

    fn can_use_tool(agent: &mut AgentPane, id: &str, input: Value) -> Vec<Value> {
        agent.ingest(json!({
            "type": "control_request",
            "request_id": id,
            "request": {"subtype": "can_use_tool", "tool_name": "Bash", "input": input},
        }))
    }

    #[test]
    fn long_or_multi_line_inputs_need_the_full_view_to_be_allowed() {
        let mut agent = agent();
        // Short and on one line: allowed from a summary.
        can_use_tool(&mut agent, "short", json!({"command": "ls"}));
        // A second line the summary would hide, a long line, and an input
        // shortened in the pane metadata.
        let hidden = "ls\nrm -rf ~/important";
        let events = can_use_tool(&mut agent, "multi", json!({"command": hidden}));
        can_use_tool(
            &mut agent,
            "long",
            json!({"command": "x".repeat(REVIEW_INPUT)}),
        );
        let big = "y".repeat(MAX_INPUT_JSON + 10);
        let shortened = can_use_tool(&mut agent, "big", json!({"command": big}));
        let review: Vec<bool> = agent.pending.iter().map(|p| p.meta.needs_review).collect();
        assert_eq!(review, [false, true, true, true]);
        assert!(agent.pending[3].meta.truncated);
        assert!(agent.pending[3].meta.input.get("perch_truncated").is_some());
        // The event has the whole input, as Allow sends it.
        assert_eq!(shortened[0]["input"]["command"], big.as_str());
        // Summaries count the lines they don't show.
        assert_eq!(
            summary("Bash", &events[0]["input"]),
            "ls (+1 more line)",
            "the hidden line is counted"
        );

        for id in ["multi", "long", "big"] {
            for decision in [AgentDecision::Allow, AgentDecision::Always] {
                let suggestion = (decision == AgentDecision::Always).then_some(0);
                let refused = agent
                    .answer(id, None, decision, suggestion, None, false)
                    .unwrap_err();
                assert!(refused.contains("review the whole input"), "{refused}");
            }
        }
        assert_eq!(agent.pending.len(), 4, "nothing was answered");
        // Deny never needs it, the full view allows, and so does a summary
        // of a short one-line input. (Past the check, sending fails here: no
        // process runs in this test.)
        let past_the_check = [
            ("multi", AgentDecision::Deny, false),
            ("long", AgentDecision::Allow, true),
            ("short", AgentDecision::Allow, false),
        ];
        for (id, decision, full_view) in past_the_check {
            let err = agent
                .answer(id, None, decision, None, None, full_view)
                .unwrap_err();
            assert_eq!(err, "the agent is not running", "{id}");
        }
    }

    #[test]
    fn inputs_too_long_to_review_are_denied_at_once() {
        let mut agent = agent();
        let huge = "z".repeat(MAX_PERMISSION_INPUT + 1);
        let events = can_use_tool(&mut agent, "huge", json!({"command": huge}));
        assert!(agent.pending.is_empty());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["kind"], "notice");
        assert!(
            events[0]["text"]
                .as_str()
                .unwrap()
                .contains("too long to review")
        );
    }

    #[test]
    fn requests_are_numbered_per_agent() {
        let mut agent = agent();
        let first = can_use_tool(&mut agent, "r1", json!({"command": "a"}));
        let second = can_use_tool(&mut agent, "r2", json!({"command": "b"}));
        assert_eq!(
            (first[0]["number"].as_u64(), second[0]["number"].as_u64()),
            (Some(1), Some(2))
        );
        let numbers: Vec<u64> = agent.pending.iter().map(|p| p.meta.number).collect();
        assert_eq!(numbers, [1, 2]);
    }
}

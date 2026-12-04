//! ACP agent panes: any agent that speaks the Agent Client Protocol
//! (JSON-RPC 2.0 over stdio, one message per line), natively or through an
//! adapter (OpenCode `opencode acp`, Pi, Gemini CLI, Goose, ...).
//!
//! The daemon sends `initialize`, then `session/new` in the pane's folder (or
//! `session/load` with the stored session id when the agent can load
//! sessions), and each prompt as `session/prompt`. `session/update`
//! notifications become the same provider-neutral events as Claude's and
//! Codex's; `session/request_permission` becomes an inbox item answered with
//! one of the options the agent offered (allow-always only when it offers one).
//!
//! perch offers the agent `fs/read_text_file` and `fs/write_text_file`, both
//! confined to the pane's folder (writes also need a folder trusted in perch
//! and never go into `.git`), and no terminal: `terminal/*` and every other
//! client method is refused. What the agent runs with its own tools is its
//! business; perch sees it only as tool calls and permission requests.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use super::{
    AgentPane, AgentSpec, MAX_INPUT_JSON, MAX_TEXT, clip, clip_json, meters, str_at,
    valid_session_id,
};

/// Permission modes of an ACP pane, applied by perch itself: `default` asks
/// for everything the agent asks about, `acceptEdits` allows edits inside the
/// pane's folder (in a trusted folder) at once and asks for the rest.
pub const ACP_MODES: &[&str] = &["default", "acceptEdits"];

/// The ACP version perch speaks.
const PROTOCOL_VERSION: u64 = 1;
/// Prompts held while the session is still starting or a turn runs.
const MAX_QUEUED: usize = 4;
/// Tool calls remembered for their permission requests and results.
const MAX_TOOLS: usize = 256;
/// Largest file the agent may read or write through perch.
pub const MAX_FILE: usize = 1 << 20;

/// What one of perch's own requests to the agent was for.
enum Call {
    Initialize,
    NewSession,
    LoadSession,
    Prompt,
    SetMode,
}

/// An open permission request: its JSON-RPC id and the options offered.
struct Request {
    id: Value,
    options: Vec<(String, String)>,
}

/// The state of one ACP agent process.
#[derive(Default)]
pub(super) struct Acp {
    next_id: u64,
    calls: HashMap<u64, Call>,
    /// `agentCapabilities.loadSession`.
    can_load: bool,
    /// The session exists: prompts go out at once.
    ready: bool,
    /// `session/load` runs: its replayed history is not new.
    loading: bool,
    queued: VecDeque<String>,
    /// A `session/prompt` is out.
    turn_active: bool,
    /// The agent's message and thoughts of the running turn, not yet emitted.
    text: String,
    thought: String,
    /// Tool calls by id: title, kind, input, locations, content (merged).
    tools: HashMap<String, Value>,
    /// Tool calls whose result was emitted.
    finished: HashSet<String>,
    /// Open permission requests by perch's `request_id`.
    requests: HashMap<String, Request>,
    /// The mode ids the agent offers (`modes.availableModes`).
    modes: Vec<String>,
    /// Files an allowed edit of this turn named: the only ones the agent may
    /// write through perch.
    approved: HashSet<PathBuf>,
    /// Requests a cancel answered: their inbox items are gone (`take_lost`).
    lost: Vec<String>,
}

/// The preset's command is the agent's ACP command (e.g. `opencode acp`); it
/// may not ask the agent to skip its own approvals.
pub(super) fn validate(spec: &AgentSpec) -> Result<(), String> {
    if let Some(arg) = spec.program[1..].iter().find(|a| {
        let a = a.to_ascii_lowercase();
        a.contains("dangerously") || a.contains("yolo") || a.contains("bypass")
    }) {
        return Err(format!(
            "an ACP agent's command can't carry '{arg}': perch answers its permission requests \
             and never bypasses them"
        ));
    }
    if !ACP_MODES.contains(&spec.permission_mode.as_str()) {
        return Err(format!(
            "permission mode '{}' is not one of {} for ACP agents",
            spec.permission_mode,
            ACP_MODES.join(", ")
        ));
    }
    if spec.model.is_some() || spec.effort.is_some() {
        return Err(
            "ACP agents pick their model and effort in their own config; perch passes none on"
                .into(),
        );
    }
    Ok(())
}

fn notice(level: &str, text: &str) -> Value {
    json!({"kind": "notice", "level": level, "text": clip(text, MAX_TEXT)})
}

/// perch's key for a request id of process `generation` (see codex.rs).
fn request_key(generation: u64, id: &Value) -> Option<String> {
    match id {
        Value::String(s) if !s.is_empty() && s.len() <= 200 => Some(format!("{generation}:s:{s}")),
        Value::Number(n) => Some(format!("{generation}:{n}")),
        _ => None,
    }
}

/// Names an agent may never write through perch: version control, the
/// settings, hooks and permission rules of agents and editors (one written
/// there could widen what the next agent run may do without asking).
const PROTECTED: &[&str] = &[
    ".git",
    ".claude",
    ".codex",
    ".opencode",
    "opencode.json",
    "opencode.jsonc",
    ".gemini",
    ".goose",
    ".mcp.json",
    ".envrc",
    ".vscode",
    ".husky",
    ".config",
    ".ssh",
    ".local",
];

/// `path` inside `root` (both canonical), and not in a protected folder or
/// file (see `PROTECTED`) when `write`. A path that doesn't exist yet is
/// checked through its parent.
pub(super) fn confine(root: &Path, path: &str, write: bool) -> Result<PathBuf, String> {
    let path = Path::new(path);
    if !path.is_absolute() {
        return Err("the path is not absolute".into());
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err("the path has . or .. in it".into());
    }
    let resolved = match path.canonicalize() {
        Ok(p) => p,
        Err(_) if write => {
            let name = path.file_name().ok_or("the path names no file")?;
            let parent = path.parent().ok_or("the path has no folder")?;
            parent
                .canonicalize()
                .map_err(|_| "its folder does not exist".to_string())?
                .join(name)
        }
        Err(e) => return Err(format!("can't read it: {e}")),
    };
    let rel = resolved
        .strip_prefix(root)
        .map_err(|_| "it is outside the agent's folder".to_string())?;
    if write
        && let Some(name) = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .find(|c| PROTECTED.contains(&c.as_ref()))
    {
        return Err(format!(
            "perch never lets an agent write into {name} (version control or agent settings)"
        ));
    }
    Ok(resolved)
}

/// Whether `file`, open, is a regular file with one name, in `root`:
/// checked on the open file itself, so a folder swapped for a link between
/// the check and the open, or a hard link to a file elsewhere, is caught.
fn opened_inside(file: &std::fs::File, root: &Path) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("it is not a regular file".into());
    }
    if meta.nlink() > 1 {
        return Err("it has other names (hard links)".into());
    }
    if !real_path(file)?.starts_with(root) {
        return Err("it is outside the agent's folder".into());
    }
    Ok(())
}

/// Where an open file really is.
fn real_path(file: &std::fs::File) -> Result<PathBuf, String> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).map_err(|e| e.to_string())
}

/// Open flags that never wait (a FIFO or device would block the daemon) and
/// never follow a link at the end.
const OPEN_FLAGS: i32 = libc::O_NONBLOCK | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// Read `file` (already confined), at most `MAX_FILE` bytes.
fn read_file(root: &Path, file: &Path) -> Result<Vec<u8>, String> {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_FLAGS)
        .open(file)
        .map_err(|e| e.to_string())?;
    opened_inside(&f, root)?;
    let mut bytes = Vec::new();
    (&mut f)
        .take(MAX_FILE as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_FILE {
        return Err(format!("it is over {MAX_FILE} bytes"));
    }
    Ok(bytes)
}

/// Write `content` to `file` (already confined). Truncates only after the
/// open file was checked; a file it created and then found outside is removed.
fn write_file(root: &Path, file: &Path, content: &[u8]) -> Result<(), String> {
    let open = |create: bool| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(create)
            .custom_flags(OPEN_FLAGS)
            .open(file)
    };
    let (mut f, created) = match open(false) {
        Ok(f) => (f, false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            (open(true).map_err(|e| e.to_string())?, true)
        }
        Err(e) => return Err(e.to_string()),
    };
    if let Err(e) = opened_inside(&f, root) {
        if created && let Ok(real) = real_path(&f) {
            let _ = std::fs::remove_file(real);
        }
        return Err(e);
    }
    f.set_len(0).map_err(|e| e.to_string())?;
    f.write_all(content).map_err(|e| e.to_string())
}

/// An agent writes nothing through perch in home or `/`, where every dotfile
/// is some program's settings.
fn writable_root(root: &Path) -> Result<(), String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .and_then(|h| h.canonicalize().ok());
    if root == Path::new("/") || home.as_deref() == Some(root) {
        return Err("the agent runs in your home folder or /, where perch writes nothing".into());
    }
    Ok(())
}

impl AgentPane {
    /// An ACP agent whose session is open (prompts go out at once).
    #[cfg(test)]
    pub fn acp_ready(&self) -> bool {
        self.acp.as_ref().is_some_and(|a| a.ready)
    }

    fn acp(&mut self) -> &mut Acp {
        self.acp.get_or_insert_with(Acp::default)
    }

    fn acp_call(&mut self, call: Call, method: &str, params: Value) -> Result<(), String> {
        let acp = self.acp();
        acp.next_id += 1;
        let id = acp.next_id;
        acp.calls.insert(id, call);
        let sent =
            self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        if sent.is_err() {
            self.acp().calls.remove(&id);
        }
        sent
    }

    fn acp_reply(&mut self, id: Value, result: Value) {
        let _ = self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn acp_error(&mut self, id: Value, code: i64, message: &str) {
        let _ = self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }));
    }

    /// A fresh process: forget the old one's state and say hello.
    pub(super) fn acp_start(&mut self) -> Result<(), String> {
        self.acp = Some(Acp::default());
        self.acp_call(
            Call::Initialize,
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": {"readTextFile": true, "writeTextFile": true},
                    "terminal": false,
                },
                "clientInfo": {"name": "perch", "title": "perch", "version": env!("CARGO_PKG_VERSION")},
            }),
        )
    }

    fn acp_cwd(&self) -> String {
        self.spec
            .workdir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    fn acp_open_session(&mut self, out: &mut Vec<Value>) {
        let cwd = self.acp_cwd();
        let stored = self.session_id.clone().filter(|s| valid_session_id(s));
        let sent = match stored {
            Some(session) if self.acp().can_load => {
                self.acp().loading = true;
                self.acp_call(
                    Call::LoadSession,
                    "session/load",
                    json!({"sessionId": session, "cwd": cwd, "mcpServers": []}),
                )
            }
            stored => {
                if stored.is_some() {
                    out.push(notice(
                        "warn",
                        "This agent can't load an earlier session; starting a new one.",
                    ));
                    self.session_id = None;
                }
                self.acp_call(
                    Call::NewSession,
                    "session/new",
                    json!({"cwd": cwd, "mcpServers": []}),
                )
            }
        };
        if let Err(e) = sent {
            out.push(notice("error", &e));
        }
    }

    fn acp_turn(&mut self, text: &str) -> Result<(), String> {
        let session = self
            .session_id
            .clone()
            .ok_or("the ACP session is not open")?;
        self.acp().turn_active = true;
        let sent = self.acp_call(
            Call::Prompt,
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]}),
        );
        if sent.is_err() {
            self.acp().turn_active = false;
        }
        sent
    }

    /// Send a prompt, or hold it while the session opens or a turn runs.
    pub(super) fn acp_prompt(&mut self, text: &str) -> Result<(), String> {
        let acp = self.acp();
        if acp.ready && !acp.turn_active {
            return self.acp_turn(text);
        }
        if acp.queued.len() >= MAX_QUEUED {
            return Err(if acp.ready {
                "the agent is busy and has prompts waiting; try again when this turn ends".into()
            } else {
                "the agent is still starting; try again in a moment".into()
            });
        }
        acp.queued.push_back(text.to_owned());
        Ok(())
    }

    pub(super) fn acp_turn_active(&mut self) -> bool {
        self.acp().turn_active
    }

    fn acp_next_prompt(&mut self, out: &mut Vec<Value>) {
        if let Some(text) = self.acp().queued.pop_front() {
            self.busy = true;
            if let Err(e) = self.acp_turn(&text) {
                out.push(notice("error", &e));
            }
        }
    }

    /// `session/cancel`; open permission requests are answered `cancelled`,
    /// as the protocol asks.
    pub(super) fn acp_cancel(&mut self) -> Result<(), String> {
        self.acp().queued.clear();
        let open: Vec<String> = self.acp().requests.keys().cloned().collect();
        for key in open {
            if let Some(request) = self.acp().requests.remove(&key) {
                self.acp_reply(request.id, json!({"outcome": {"outcome": "cancelled"}}));
                self.pending.retain(|p| p.meta.request_id != key);
                self.acp().lost.push(key);
            }
        }
        let Some(session) = self.session_id.clone() else {
            return Ok(());
        };
        if !self.acp().turn_active {
            return Ok(());
        }
        self.send(&json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}}))
    }

    /// The mode changed in perch: tell the agent too when it offers the same
    /// mode id (perch applies the mode itself either way).
    pub(super) fn acp_set_mode(&mut self, mode: &str) -> Result<(), String> {
        let offered = self.acp().modes.iter().any(|m| m == mode);
        match self.session_id.clone() {
            Some(session) if offered => self.acp_call(
                Call::SetMode,
                "session/set_mode",
                json!({"sessionId": session, "modeId": mode}),
            ),
            _ => Ok(()),
        }
    }

    /// Answer approval `request_id` with the decision `response` (Claude's
    /// shape) as one of the options the agent offered.
    pub(super) fn acp_respond(&mut self, request_id: &str, response: &Value) -> Result<(), String> {
        let request = self
            .acp()
            .requests
            .get(request_id)
            .ok_or("that approval request is not open")?;
        let pick = |kinds: &[&str]| {
            kinds.iter().find_map(|k| {
                request
                    .options
                    .iter()
                    .find(|(_, kind)| kind == k)
                    .map(|(id, _)| id.clone())
            })
        };
        let option = match str_at(response, "behavior") {
            Some("allow") => {
                let always = response["updatedPermissions"][0]["type"] == "acpAllowAlways";
                let kinds: &[&str] = if always {
                    &["allow_always"]
                } else {
                    &["allow_once"]
                };
                Some(pick(kinds).ok_or("the agent offered no option for that")?)
            }
            _ => pick(&["reject_once", "reject_always"]),
        };
        let outcome = match option {
            Some(id) => json!({"outcome": "selected", "optionId": id}),
            None => json!({"outcome": "cancelled"}),
        };
        let request = self.acp().requests.remove(request_id).unwrap();
        if str_at(response, "behavior") == Some("allow") {
            let tool = self
                .pending
                .iter()
                .find(|p| p.meta.request_id == request_id)
                .and_then(|p| p.meta.tool_use_id.clone());
            let tool = tool.and_then(|id| self.acp().tools.get(&id).cloned());
            if let Some(tool) = tool {
                self.acp_approve(&tool);
            }
        }
        self.acp_reply(request.id, json!({"outcome": outcome}));
        Ok(())
    }

    /// Requests a cancel answered, for `decision: lost` events.
    pub fn acp_take_lost(&mut self) -> Vec<String> {
        self.acp
            .as_mut()
            .map(|a| std::mem::take(&mut a.lost))
            .unwrap_or_default()
    }

    /// The files an allowed tool call names: the agent may write them now.
    fn acp_approve(&mut self, tool: &Value) {
        let Ok(root) = self.acp_root() else {
            return;
        };
        let paths: Vec<PathBuf> = Self::acp_paths(tool)
            .into_iter()
            .filter_map(|p| confine(&root, p, true).ok())
            .collect();
        let acp = self.acp();
        for path in paths {
            if acp.approved.len() < MAX_TOOLS {
                acp.approved.insert(path);
            }
        }
    }

    /// Every path a tool call names: its locations and its diffs.
    fn acp_paths(tool: &Value) -> Vec<&str> {
        tool["locations"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|l| str_at(l, "path").unwrap_or(""))
            .chain(
                tool["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|c| str_at(c, "type") == Some("diff"))
                    .map(|c| str_at(c, "path").unwrap_or("")),
            )
            .collect()
    }

    /// Turn one message from the agent into events.
    pub(super) fn acp_ingest(&mut self, message: Value) -> Vec<Value> {
        let method = str_at(&message, "method").map(str::to_owned);
        match (method, message.get("id").cloned()) {
            (Some(method), Some(id)) => self.acp_request(&method, id, &message["params"]),
            (Some(method), None) => self.acp_notification(&method, &message["params"]),
            (None, Some(id)) => self.acp_response(&id, &message),
            (None, None) => Vec::new(),
        }
    }

    /// Emit the text and thoughts gathered so far, thoughts first.
    fn acp_flush(&mut self, out: &mut Vec<Value>) {
        let acp = self.acp();
        let thought = std::mem::take(&mut acp.thought);
        let text = std::mem::take(&mut acp.text);
        if !thought.trim().is_empty() {
            out.push(json!({"kind": "reasoning", "text": clip(thought.trim(), MAX_TEXT)}));
        }
        if !text.trim().is_empty() {
            out.push(json!({"kind": "text", "text": clip(text.trim(), MAX_TEXT)}));
        }
    }

    fn acp_response(&mut self, id: &Value, message: &Value) -> Vec<Value> {
        let Some(call) = id.as_u64().and_then(|id| self.acp().calls.remove(&id)) else {
            return Vec::new();
        };
        let error = message
            .get("error")
            .map(|e| clip(str_at(e, "message").unwrap_or("request failed"), 2000));
        let result = message.get("result").unwrap_or(&Value::Null);
        let mut out = Vec::new();
        match (call, error) {
            (Call::Initialize, None) => {
                let version = result["protocolVersion"].as_u64();
                if version != Some(PROTOCOL_VERSION) {
                    self.kill();
                    out.push(notice(
                        "error",
                        &format!(
                            "The agent speaks ACP version {}, perch speaks {PROTOCOL_VERSION}; it was stopped.",
                            version.map_or("?".into(), |v| v.to_string())
                        ),
                    ));
                    return out;
                }
                self.acp().can_load = result["agentCapabilities"]["loadSession"] == true;
                self.acp_open_session(&mut out);
            }
            (Call::Initialize, Some(e)) => {
                out.push(notice("error", &format!("The agent refused to start: {e}")));
            }
            (call @ (Call::NewSession | Call::LoadSession), None) => {
                let new = matches!(call, Call::NewSession);
                if new {
                    match str_at(result, "sessionId") {
                        Some(id) if valid_session_id(id) => self.session_id = Some(id.into()),
                        _ => {
                            self.session_id = None;
                            out.push(notice(
                                "error",
                                "The agent reported a session id perch doesn't accept; it can't run",
                            ));
                            return out;
                        }
                    }
                    self.meters.new_session();
                    if self.plan.as_ref().is_some_and(|p| p.provider == "acp") {
                        self.plan = None;
                    }
                }
                let modes = result["modes"]["availableModes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|m| str_at(m, "id"))
                    .take(32)
                    .map(|m| clip(m, 100))
                    .collect();
                self.model = str_at(&result["models"], "currentModelId").map(|m| clip(m, 100));
                let acp = self.acp();
                acp.modes = modes;
                acp.loading = false;
                acp.ready = true;
                out.push(json!({
                    "kind": "session",
                    "session_id": self.session_id,
                    "model": self.model,
                }));
                let mode = self.spec.permission_mode.clone();
                if let Err(e) = self.acp_set_mode(&mode) {
                    out.push(notice("warn", &e));
                }
                self.acp_next_prompt(&mut out);
            }
            (Call::LoadSession, Some(e)) => {
                let old = self.session_id.take().unwrap_or_default();
                self.acp().loading = false;
                out.push(notice(
                    "warn",
                    &format!("The agent could not load session {old} ({e}); starting a new one."),
                ));
                if self.brief_writing() {
                    self.acp().queued.clear();
                    self.busy = false;
                    self.brief = None;
                    out.push(json!({"kind": "brief", "state": "failed",
                        "reason": "the agent could not load the session, so it has nothing to brief from"}));
                }
                self.acp_open_session(&mut out);
            }
            (Call::NewSession, Some(e)) => {
                self.busy = false;
                self.acp().queued.clear();
                out.push(notice(
                    "error",
                    &format!(
                        "The agent could not start a session: {e}. If it needs a sign-in, sign \
                         in with its own CLI first."
                    ),
                ));
            }
            (Call::Prompt, error) => {
                self.acp_flush(&mut out);
                self.busy = false;
                self.acp().turn_active = false;
                let acp = self.acp();
                acp.tools.clear();
                acp.finished.clear();
                acp.approved.clear();
                let stop = str_at(result, "stopReason").unwrap_or("end_turn");
                let failed = error.is_some() || stop == "refusal";
                if let Some(total) = meters::tokens(&result["usage"]["totalTokens"]) {
                    self.meters.total_tokens = Some(
                        self.meters
                            .total_tokens
                            .unwrap_or(0)
                            .saturating_add(total)
                            .min(meters::MAX_TOKENS),
                    );
                }
                out.push(json!({
                    "kind": "turn_end",
                    "subtype": if error.is_some() { "failed".to_string() } else { clip(stop, 100) },
                    "is_error": failed,
                    "text": error,
                    "duration_ms": null,
                    "cost_usd": null,
                }));
                self.acp_next_prompt(&mut out);
            }
            (Call::SetMode, None) => {}
            (Call::SetMode, Some(e)) => {
                out.push(notice(
                    "warn",
                    &format!("The agent did not switch modes: {e}"),
                ));
            }
        }
        out
    }

    /// The tool call `update` merged into what perch knows about it.
    fn acp_tool(&mut self, update: &Value) -> Option<(String, Value, bool)> {
        let id = clip(str_at(update, "toolCallId")?, 200);
        let acp = self.acp();
        if !acp.tools.contains_key(&id) && acp.tools.len() >= MAX_TOOLS {
            return None;
        }
        let known = acp.tools.contains_key(&id);
        let tool = acp.tools.entry(id.clone()).or_insert_with(|| json!({}));
        for key in [
            "title",
            "kind",
            "status",
            "rawInput",
            "rawOutput",
            "locations",
            "content",
        ] {
            // What kind of tool it is never changes once seen: a later
            // update can't relabel a command as an edit.
            if key == "kind" && tool.get("kind").is_some() {
                continue;
            }
            if let Some(v) = update.get(key).filter(|v| !v.is_null()) {
                tool[key] = clip_json(v, MAX_INPUT_JSON);
            }
        }
        Some((id, tool.clone(), known))
    }

    /// The input of a tool call as perch shows it.
    fn acp_input(tool: &Value) -> Value {
        let mut input = json!({});
        if let Some(raw) = tool.get("rawInput").filter(|v| !v.is_null()) {
            input = if raw.is_object() {
                raw.clone()
            } else {
                json!({"input": raw})
            };
        }
        let paths: Vec<&str> = tool["locations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| str_at(l, "path"))
            .collect();
        if !paths.is_empty() && input.get("locations").is_none() {
            input["locations"] = json!(paths);
        }
        let diffs: Vec<Value> = tool["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| str_at(c, "type") == Some("diff"))
            .map(|c| json!({"path": c["path"], "oldText": c["oldText"], "newText": c["newText"]}))
            .collect();
        if !diffs.is_empty() && input.get("diff").is_none() {
            input["diff"] = json!(diffs);
        }
        if input.as_object().is_some_and(|o| o.is_empty())
            && let Some(title) = str_at(tool, "title")
        {
            input["title"] = title.into();
        }
        input
    }

    fn acp_tool_name(tool: &Value) -> String {
        let name = str_at(tool, "kind")
            .filter(|k| *k != "other")
            .or_else(|| str_at(tool, "title"))
            .unwrap_or("tool");
        clip(name, 200)
    }

    /// A tool call's text output: its text content, else `rawOutput`.
    fn acp_output(tool: &Value) -> String {
        let text: Vec<String> = tool["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|c| match str_at(c, "type") {
                Some("content") => str_at(&c["content"], "text").map(String::from),
                Some("diff") => str_at(c, "path").map(|p| format!("edited {p}")),
                _ => None,
            })
            .collect();
        if !text.is_empty() {
            return text.join("\n");
        }
        match tool.get("rawOutput") {
            Some(Value::String(s)) => s.clone(),
            Some(v) if !v.is_null() => v.to_string(),
            _ => String::new(),
        }
    }

    /// Events for a tool call or its update: `tool_use` the first time it is
    /// seen, `tool_result` once it completed or failed.
    fn acp_tool_events(&mut self, update: &Value, out: &mut Vec<Value>) {
        let Some((id, tool, known)) = self.acp_tool(update) else {
            return;
        };
        if !known {
            self.acp_flush(out);
            out.push(json!({
                "kind": "tool_use",
                "tool_use_id": id,
                "name": Self::acp_tool_name(&tool),
                "input": clip_json(&Self::acp_input(&tool), MAX_INPUT_JSON),
            }));
        }
        let status = str_at(&tool, "status").unwrap_or("");
        if matches!(status, "completed" | "failed") && self.acp().finished.insert(id.clone()) {
            out.push(json!({
                "kind": "tool_result",
                "tool_use_id": id,
                "is_error": status == "failed",
                "text": clip(&Self::acp_output(&tool), MAX_TEXT),
            }));
        }
    }

    fn acp_notification(&mut self, method: &str, params: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        if method != "session/update"
            || self.session_id.is_none()
            || str_at(params, "sessionId") != self.session_id.as_deref()
            || self.acp().loading
        {
            return out;
        }
        let update = &params["update"];
        match str_at(update, "sessionUpdate").unwrap_or("") {
            "agent_message_chunk" => {
                if let Some(text) = str_at(&update["content"], "text") {
                    let acp = self.acp();
                    if acp.text.len() < MAX_TEXT * 2 {
                        acp.text.push_str(text);
                    }
                }
            }
            "agent_thought_chunk" => {
                if let Some(text) = str_at(&update["content"], "text") {
                    let acp = self.acp();
                    if acp.thought.len() < MAX_TEXT * 2 {
                        acp.thought.push_str(text);
                    }
                }
            }
            "tool_call" | "tool_call_update" => self.acp_tool_events(update, &mut out),
            "plan" => {
                if let Some(plan) =
                    super::plan::from_acp(update, crate::server::agent_panes::now_ms())
                {
                    super::plan::replace(&mut self.plan, plan);
                }
            }
            _ => {}
        }
        out
    }

    /// A request from the agent: a permission, a file read or write, or
    /// something perch refuses.
    fn acp_request(&mut self, method: &str, id: Value, params: &Value) -> Vec<Value> {
        let session_ok =
            self.session_id.is_some() && str_at(params, "sessionId") == self.session_id.as_deref();
        match method {
            "session/request_permission" if session_ok => self.acp_permission(id, params),
            "fs/read_text_file" if session_ok => self.acp_read(id, params),
            "fs/write_text_file" if session_ok => self.acp_write(id, params),
            _ => {
                self.acp_error(
                    id,
                    -32601,
                    &format!("{} is not supported by perch", clip(method, 100)),
                );
                vec![notice(
                    "warn",
                    &format!(
                        "Refused an agent request perch doesn't support: {}",
                        clip(method, 100)
                    ),
                )]
            }
        }
    }

    /// The pane's folder, resolved, or why the agent can't touch files.
    fn acp_root(&self) -> Result<PathBuf, String> {
        self.spec
            .workdir()
            .and_then(|d| d.canonicalize().ok())
            .ok_or_else(|| "the agent has no folder".to_string())
    }

    fn acp_read(&mut self, id: Value, params: &Value) -> Vec<Value> {
        let path = str_at(params, "path").unwrap_or("");
        let read = self.acp_root().and_then(|root| {
            let file = confine(&root, path, false)?;
            let bytes = read_file(&root, &file)?;
            let text = String::from_utf8(bytes).map_err(|_| "it is not text".to_string())?;
            let skip = params["line"].as_u64().unwrap_or(1).saturating_sub(1) as usize;
            let take = params["limit"].as_u64().map_or(usize::MAX, |n| n as usize);
            if skip == 0 && take == usize::MAX {
                return Ok(text);
            }
            Ok(text
                .split_inclusive('\n')
                .skip(skip)
                .take(take)
                .collect::<String>())
        });
        match read {
            Ok(content) => {
                self.acp_reply(id, json!({"content": content}));
                Vec::new()
            }
            Err(e) => {
                self.acp_error(
                    id,
                    -32000,
                    &format!("perch refused to read {}: {e}", clip(path, 300)),
                );
                Vec::new()
            }
        }
    }

    fn acp_write(&mut self, id: Value, params: &Value) -> Vec<Value> {
        let path = str_at(params, "path").unwrap_or("");
        let content = str_at(params, "content");
        let trusted = self.spec.project_settings;
        let approved = if self.brief_writing() {
            HashSet::new()
        } else {
            self.acp().approved.clone()
        };
        let written = self.acp_root().and_then(|root| {
            if !trusted {
                return Err("the folder is not trusted in perch (/trust trusts it)".into());
            }
            let content = content.ok_or("there is no content")?;
            if content.len() > MAX_FILE {
                return Err(format!("the content is over {MAX_FILE} bytes"));
            }
            writable_root(&root)?;
            let file = confine(&root, path, true)?;
            if !approved.contains(&file) {
                return Err(
                    "no edit of this file was allowed in this turn (perch writes only files an \
                     allowed edit names)"
                        .into(),
                );
            }
            write_file(&root, &file, content.as_bytes())
        });
        match written {
            Ok(()) => {
                self.acp_reply(id, Value::Null);
                Vec::new()
            }
            Err(e) => {
                let why = format!("perch refused to write {}: {e}", clip(path, 300));
                self.acp_error(id, -32000, &why);
                vec![notice(
                    "warn",
                    &format!("Refused a file write: {}", &why[6..]),
                )]
            }
        }
    }

    /// Whether every location of `tool` is inside the pane's folder.
    fn acp_all_inside(&self, tool: &Value) -> bool {
        let Ok(root) = self.acp_root() else {
            return false;
        };
        let paths = Self::acp_paths(tool);
        !paths.is_empty() && paths.iter().all(|p| confine(&root, p, true).is_ok())
    }

    fn acp_permission(&mut self, id: Value, params: &Value) -> Vec<Value> {
        let Some(key) = request_key(self.generation, &id) else {
            self.acp_error(id, -32600, "invalid request id");
            return Vec::new();
        };
        if self.acp().requests.contains_key(&key)
            || self.pending.iter().any(|p| p.meta.request_id == key)
        {
            self.acp_error(id, -32600, "duplicate request id");
            self.acp().requests.remove(&key);
            let mut out = vec![notice(
                "warn",
                "The agent sent a second request with the id of an open one; perch refused it and closed both.",
            )];
            if let Some(i) = self.pending.iter().position(|p| p.meta.request_id == key) {
                self.pending.remove(i);
                out.push(json!({"kind": "decision", "request_id": key, "behavior": "lost"}));
            }
            return out;
        }
        let options: Vec<(String, String)> = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| {
                let id = str_at(o, "optionId").filter(|i| !i.is_empty() && i.len() <= 200)?;
                let kind = str_at(o, "kind")?;
                matches!(
                    kind,
                    "allow_once" | "allow_always" | "reject_once" | "reject_always"
                )
                .then(|| (id.to_string(), kind.to_string()))
            })
            .take(16)
            .collect();
        let mut out = Vec::new();
        let ids: HashSet<&str> = options.iter().map(|(id, _)| id.as_str()).collect();
        if ids.len() != options.len() {
            self.acp_reply(id, json!({"outcome": {"outcome": "cancelled"}}));
            out.push(notice(
                "warn",
                "Declined an agent permission request whose options share an id.",
            ));
            return out;
        }
        // The request carries the tool call (or an update of one seen before).
        let tool = match self.acp_tool(&params["toolCall"]) {
            Some((tool_id, tool, known)) => {
                if !known {
                    self.acp_flush(&mut out);
                    out.push(json!({
                        "kind": "tool_use",
                        "tool_use_id": tool_id,
                        "name": Self::acp_tool_name(&tool),
                        "input": clip_json(&Self::acp_input(&tool), MAX_INPUT_JSON),
                    }));
                }
                Some((tool_id, tool))
            }
            None => None,
        };
        let Some((tool_id, tool)) = tool else {
            self.acp_reply(id, json!({"outcome": {"outcome": "cancelled"}}));
            out.push(notice(
                "warn",
                "Declined an agent permission request without a tool call to show.",
            ));
            return out;
        };
        if !options
            .iter()
            .any(|(_, k)| k == "allow_once" || k == "allow_always")
        {
            self.acp_reply(id, json!({"outcome": {"outcome": "cancelled"}}));
            out.push(notice(
                "warn",
                "Declined an agent permission request that offered no way to allow it.",
            ));
            return out;
        }
        // Accept edits: an edit whose every file is inside a trusted folder
        // runs without asking.
        let allow_once = options.iter().find(|(_, k)| k == "allow_once");
        let has_diff = tool["content"]
            .as_array()
            .is_some_and(|c| c.iter().any(|c| str_at(c, "type") == Some("diff")));
        if self.spec.permission_mode == "acceptEdits"
            && self.spec.project_settings
            && !self.brief_writing()
            && str_at(&tool, "kind") == Some("edit")
            && has_diff
            && self.acp_all_inside(&tool)
            && self.acp_root().is_ok_and(|r| writable_root(&r).is_ok())
            && let Some((option, _)) = allow_once
        {
            let option = option.clone();
            self.acp_approve(&tool);
            self.acp_reply(
                id,
                json!({"outcome": {"outcome": "selected", "optionId": option}}),
            );
            return out;
        }
        let input = Self::acp_input(&tool);
        let outside = (tool["locations"].is_array() || tool["content"].is_array())
            && !self.acp_all_inside(&tool);
        let suggestions = if options.iter().any(|(_, k)| k == "allow_always") {
            json!([{"type": "acpAllowAlways", "destination": "session"}])
        } else {
            json!([])
        };
        self.acp()
            .requests
            .insert(key.clone(), Request { id, options });
        let request = json!({
            "tool_name": Self::acp_tool_name(&tool),
            "tool_use_id": tool_id,
            "description": str_at(&tool, "title").map(|t| clip(t, MAX_TEXT)),
            "input": input,
            "permission_suggestions": suggestions,
            "needs_review": outside,
        });
        out.extend(self.permission(key.clone(), &request));
        if !self.pending.iter().any(|p| p.meta.request_id == key) {
            self.acp().requests.remove(&key);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confine_keeps_paths_inside_the_folder_and_out_of_git() {
        let root = std::env::temp_dir().join(format!("perch-acp-confine-{}", std::process::id()));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.txt"), "a").unwrap();
        let root = root.canonicalize().unwrap();
        let r = root.display();
        assert!(confine(&root, &format!("{r}/src/a.txt"), false).is_ok());
        assert!(confine(&root, &format!("{r}/src/new.txt"), true).is_ok());
        assert!(confine(&root, &format!("{r}/.git/hooks/pre-commit"), true).is_err());
        assert!(confine(&root, &format!("{r}/src/../../x"), true).is_err());
        assert!(confine(&root, "/etc/passwd", false).is_err());
        assert!(confine(&root, "relative.txt", true).is_err());
        assert!(confine(&root, &format!("{r}/missing/x.txt"), true).is_err());
        // A link out of the folder is followed, and so refused.
        std::os::unix::fs::symlink("/etc", root.join("etc-link")).unwrap();
        assert!(confine(&root, &format!("{r}/etc-link/passwd"), false).is_err());
        assert!(confine(&root, &format!("{r}/etc-link/new"), true).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }
}

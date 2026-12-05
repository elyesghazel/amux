//! Codex agent panes: `codex app-server` over stdio (JSON-RPC, one message per
//! line, no `jsonrpc` field).
//!
//! The daemon sends `initialize`, then `initialized`, then `thread/start` in
//! the pane's folder (or `thread/resume` with the stored thread id), and each
//! prompt as `turn/start`. Codex's items and its approval requests become the
//! same provider-neutral events and inbox items as Claude's: a command or file
//! change approval is a `permission` event answered with Codex's own decision
//! values (`accept`, `acceptForSession`, `decline`).
//!
//! Every thread is started with an explicit approval policy (`on-request` or
//! `untrusted`, never `never`), sandbox (`workspace-write` or `read-only`, never
//! `danger-full-access`) and `approvalsReviewer: "user"`, so neither the user's
//! nor the project's Codex config can turn approvals off or hand them to an
//! automatic reviewer. In a folder not trusted in perch, the folder and every
//! folder above it are marked untrusted for Codex (`-c projects=...`), so Codex
//! loads no project-local config, hooks or exec policies there.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{
    AgentPane, AgentSpec, MAX_INPUT_JSON, MAX_PERMISSION_INPUT, MAX_TEXT, clip, clip_json, meters,
    result_text, str_at, usage, valid_session_id, validate_model,
};

/// Permission modes of a Codex pane: `default` (approval `on-request`, sandbox
/// `workspace-write`), `untrusted` (asks before anything but known-safe reads)
/// and `read-only` (approval `on-request`, read-only sandbox).
pub const CODEX_MODES: &[&str] = &["default", "untrusted", "read-only"];

/// How long a Codex process may take to confirm a fork.
const FORK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Prompts held while the thread is still starting.
const MAX_QUEUED: usize = 4;
/// File-change items whose changes are kept for approval requests.
const MAX_ITEMS: usize = 64;

/// Notifications perch doesn't use; Codex leaves them out of the stream.
const OPT_OUT: &[&str] = &[
    "item/agentMessage/delta",
    "item/plan/delta",
    "item/reasoning/summaryTextDelta",
    "item/reasoning/summaryPartAdded",
    "item/reasoning/textDelta",
    "item/commandExecution/outputDelta",
    "item/fileChange/outputDelta",
    "rawResponseItem/completed",
];

/// What one of perch's own requests to the app-server was for.
enum Call {
    Initialize,
    Thread(ThreadOpen),
    Turn,
    /// The steered prompt goes back to the queue if Codex refuses it.
    Steer(crate::proto::QueuedPrompt),
    Interrupt,
    Config,
    Limits,
    ResetCredit,
}

enum ThreadOpen {
    Start,
    Resume,
    Fork,
}

/// The state of one app-server process.
#[derive(Default)]
pub(super) struct Codex {
    next_id: u64,
    calls: HashMap<String, Call>,
    /// The thread exists: prompts go out as `turn/start` at once.
    ready: bool,
    queued: VecDeque<String>,
    /// A `turn/start` went out or a turn runs: further prompts wait in
    /// `queued` until `turn/completed`.
    turn_active: bool,
    turn_id: Option<String>,
    /// Ctrl+C came before the turn's id: interrupt it once the id arrives.
    interrupt_wanted: bool,
    /// The approval policy and sandbox the thread was opened with, to check
    /// Codex's answer against.
    sent: Option<(&'static str, &'static str)>,
    /// Open approval requests: perch's `request_id` to the JSON-RPC id.
    requests: HashMap<String, Value>,
    /// The changes of file-change items, by item id, for their approvals.
    changes: HashMap<String, Value>,
    /// `model_auto_compact_token_limit`, when the user's config sets one
    /// that counts the whole context.
    compact_limit: Option<u64>,
    /// The context when the running compaction started.
    compacting: Option<Option<u64>>,
    /// This process reports compactions as `contextCompaction` items, so the
    /// deprecated `thread/compacted` would repeat them.
    compaction_items: bool,
    /// The rate limits read that is out: its request id and when it went (ms).
    limits: Option<(String, u64)>,
    /// Another read was asked for meanwhile.
    limits_again: bool,
}

/// Codex's preset command is only the program: perch adds `app-server` and
/// every setting that matters itself, so no argument may come from a preset
/// (`-c`, `--enable`, `--listen`, `--dangerously-*` and the rest).
pub(super) fn validate(spec: &AgentSpec) -> Result<(), String> {
    if let Some(arg) = spec.program.get(1) {
        return Err(format!(
            "a codex agent preset's command is only the program, not '{arg}': perch adds \
             `app-server` and sets the approval policy, sandbox and folder trust itself"
        ));
    }
    if !CODEX_MODES.contains(&spec.permission_mode.as_str()) {
        return Err(format!(
            "permission mode '{}' is not one of {} for codex",
            spec.permission_mode,
            CODEX_MODES.join(", ")
        ));
    }
    validate_model(spec.model.as_deref())?;
    super::validate_effort("codex", spec.effort.as_deref())
}

/// `codex app-server`, plus the untrusted marks for a folder not trusted in perch.
pub(super) fn argv(spec: &AgentSpec) -> Vec<String> {
    let mut argv = vec![spec.program[0].clone(), "app-server".into()];
    if !spec.project_settings
        && let Some(dir) = spec.workdir()
    {
        argv.push("-c".into());
        argv.push(untrusted_projects(&dir));
    }
    argv
}

/// `projects={"/a/b"={trust_level="untrusted"}, "/a"=..., "/"=...}`: Codex
/// takes trust from the folder or a parent (the repository root), so every
/// one of them is marked, in both the given and the resolved spelling.
fn untrusted_projects(dir: &Path) -> String {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let resolved = dir.canonicalize().ok();
    for start in std::iter::once(dir.to_path_buf()).chain(resolved) {
        for d in start.ancestors() {
            if !dirs.iter().any(|known| known == d) {
                dirs.push(d.to_path_buf());
            }
        }
    }
    let entries: Vec<String> = dirs
        .iter()
        .map(|d| {
            format!(
                "{}={{trust_level=\"untrusted\"}}",
                toml_string(&d.to_string_lossy())
            )
        })
        .collect();
    format!("projects={{{}}}", entries.join(","))
}

/// A TOML basic string.
fn toml_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `approvalPolicy` and `sandbox` for a permission mode. Never `never` and
/// never `danger-full-access`.
fn policy(mode: &str) -> (&'static str, &'static str) {
    match mode {
        "untrusted" => ("untrusted", "workspace-write"),
        "read-only" => ("on-request", "read-only"),
        _ => ("on-request", "workspace-write"),
    }
}

/// Why Codex must run with the `read-only` sandbox in `dir` whatever the
/// mode: home, `/`, or a folder holding (or inside) perch's config or state
/// or Codex's own home. `workspace-write` there would let Codex change
/// perch's trusted folders, presets or its own config without asking.
pub(super) fn protected_folder(dir: &Path) -> Option<&'static str> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut guarded = vec![crate::config::config_dir()];
    guarded.extend(dirs::config_dir().map(|d| d.join("amux")));
    guarded.extend(crate::ipc::state_dir().ok());
    match std::env::var_os("CODEX_HOME") {
        Some(codex) => guarded.push(PathBuf::from(codex)),
        None => guarded.extend(home.as_ref().map(|h| h.join(".codex"))),
    }
    protected_in(dir, home.as_deref(), &guarded)
}

fn protected_in(dir: &Path, home: Option<&Path>, guarded: &[PathBuf]) -> Option<&'static str> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let dir = canon(dir);
    if dir.parent().is_none() {
        return Some("the root folder");
    }
    if home.is_some_and(|h| canon(h) == dir) {
        return Some("your home folder");
    }
    guarded
        .iter()
        .map(|g| canon(g))
        .any(|g| g.starts_with(&dir) || dir.starts_with(&g))
        .then_some("a folder that holds perch's or Codex's own settings")
}

/// The sandbox Codex reports in a thread response for one perch sends.
fn reported_sandbox(sent: &str) -> &'static str {
    match sent {
        "workspace-write" => "workspaceWrite",
        _ => "readOnly",
    }
}

/// A JSON-RPC id as perch's `request_id`: the process generation, then a
/// number in decimal or a string with an `s:` prefix, so `7` and `"7"` are
/// never the same request, and an answer meant for a request of an earlier
/// process (Codex numbers them from the start again) never reaches a later
/// one.
fn request_key(generation: u64, id: &Value) -> Option<String> {
    match id {
        Value::String(s) if !s.is_empty() && s.len() <= 200 => Some(format!("{generation}:s:{s}")),
        Value::Number(n) => Some(format!("{generation}:{n}")),
        _ => None,
    }
}

/// Fields of a command approval perch knows how to show. A non-null field
/// outside this list could change what the command does unseen, so the
/// request is declined (checked against Codex 0.166's generated schema).
const COMMAND_FIELDS: &[&str] = &[
    "threadId",
    "turnId",
    "itemId",
    "approvalId",
    "startedAtMs",
    "environmentId",
    "reason",
    "command",
    "cwd",
    "kind",
    "networkApprovalContext",
    "commandActions",
    "availableDecisions",
    "proposedExecpolicyAmendment",
    "proposedNetworkPolicyAmendments",
];

fn notice(level: &str, text: &str) -> Value {
    json!({"kind": "notice", "level": level, "text": clip(text, MAX_TEXT)})
}

impl AgentPane {
    /// A Codex agent whose thread is open (prompts go out at once).
    #[cfg(test)]
    pub fn codex_ready(&self) -> bool {
        self.codex.as_ref().is_some_and(|c| c.ready)
    }

    /// The running Codex turn's id, once known.
    pub fn codex_running_turn(&self) -> Option<&str> {
        self.codex.as_ref().and_then(|c| c.turn_id.as_deref())
    }

    fn codex(&mut self) -> &mut Codex {
        self.codex.get_or_insert_with(Codex::default)
    }

    /// Send a request and remember what it was for.
    fn codex_call(&mut self, call: Call, method: &str, params: Value) -> Result<(), String> {
        let codex = self.codex();
        codex.next_id += 1;
        let id = format!("perch-{}", codex.next_id);
        codex.calls.insert(id.clone(), call);
        let sent = self.send(&json!({"id": id, "method": method, "params": params}));
        if sent.is_err() {
            // Nothing will answer it.
            self.codex().calls.remove(&id);
        }
        sent
    }

    /// A fresh process: forget the old one's state and say hello.
    pub(super) fn codex_start(&mut self) -> Result<(), String> {
        self.codex = Some(Codex::default());
        self.codex_call(
            Call::Initialize,
            "initialize",
            json!({
                "clientInfo": {"name": "perch", "title": "perch", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {
                    "experimentalApi": false,
                    "requestAttestation": false,
                    "optOutNotificationMethods": OPT_OUT,
                },
            }),
        )
    }

    /// The approval policy and sandbox for this agent: `read-only` in a folder
    /// not trusted in perch or a protected one (see `protected_folder`).
    fn codex_policy(&self) -> (&'static str, &'static str) {
        let (approval, sandbox) = policy(&self.spec.permission_mode);
        let protected = self
            .spec
            .workdir()
            .is_none_or(|d| protected_folder(&d).is_some());
        if !self.spec.project_settings || protected {
            return (approval, "read-only");
        }
        (approval, sandbox)
    }

    /// The settings for opening any thread.
    fn codex_thread_params(&mut self) -> Value {
        let (approval, sandbox) = self.codex_policy();
        self.codex().sent = Some((approval, sandbox));
        let mut params = json!({
            "approvalPolicy": approval,
            "approvalsReviewer": "user",
            "sandbox": sandbox,
        });
        if let Some(dir) = self.spec.workdir() {
            params["cwd"] = dir.to_string_lossy().into();
        }
        if let Some(model) = &self.spec.model {
            params["model"] = model.clone().into();
        }
        params
    }

    fn codex_open_thread(&mut self) -> Result<(), String> {
        let mut params = self.codex_thread_params();
        if let Some(point) = &self.codex_fork {
            if self.session_id.is_some()
                || !valid_session_id(&point.thread)
                || !valid_session_id(&point.turn)
            {
                return Err("invalid Codex fork point".into());
            }
            params["threadId"] = point.thread.clone().into();
            params["lastTurnId"] = point.turn.clone().into();
            params["excludeTurns"] = false.into();
            return self.codex_call(Call::Thread(ThreadOpen::Fork), "thread/fork", params);
        }
        match self.session_id.clone().filter(|s| valid_session_id(s)) {
            Some(thread) => {
                params["threadId"] = thread.into();
                params["excludeTurns"] = true.into();
                self.codex_call(Call::Thread(ThreadOpen::Resume), "thread/resume", params)
            }
            None => self.codex_call(Call::Thread(ThreadOpen::Start), "thread/start", params),
        }
    }

    /// A turn's params. The model and effort go with every turn, so a
    /// switch in a client (#77) takes effect on the next turn without a
    /// restart.
    fn codex_turn_params(&self, thread: String, text: &str) -> Value {
        let mut params = json!({
            "threadId": thread,
            "input": [{"type": "text", "text": text, "text_elements": []}],
        });
        if let Some(model) = &self.spec.model {
            params["model"] = model.clone().into();
        }
        if let Some(effort) = &self.spec.effort {
            params["effort"] = effort.clone().into();
        }
        params
    }

    fn codex_turn(&mut self, text: &str) -> Result<(), String> {
        let thread = self
            .session_id
            .clone()
            .ok_or("the Codex thread is not open")?;
        self.codex().turn_active = true;
        self.codex_call(
            Call::Turn,
            "turn/start",
            self.codex_turn_params(thread, text),
        )
    }

    /// Send a prompt as a turn, or hold it while the thread opens or a turn
    /// runs (it goes out when that turn completes).
    pub(super) fn codex_prompt(&mut self, text: &str) -> Result<(), String> {
        let codex = self.codex();
        if codex.ready && !codex.turn_active {
            return self.codex_turn(text);
        }
        if codex.queued.len() >= MAX_QUEUED {
            return Err(if codex.ready {
                "Codex is busy and has prompts waiting; try again when this turn ends".into()
            } else {
                "Codex is still starting; try again in a moment".into()
            });
        }
        codex.queued.push_back(text.to_owned());
        Ok(())
    }

    /// Add input to the running turn with `turn/steer` (#80). Needs the
    /// turn's id, which comes shortly after it starts.
    pub(super) fn codex_steer(&mut self, item: &crate::proto::QueuedPrompt) -> Result<(), String> {
        let Some(turn) = self.codex().turn_id.clone() else {
            return Err("the Codex turn has not started yet; try again in a moment".into());
        };
        let thread = self
            .session_id
            .clone()
            .ok_or("the Codex thread is not open")?;
        self.codex_call(
            Call::Steer(item.clone()),
            "turn/steer",
            json!({
                "threadId": thread,
                "expectedTurnId": turn,
                "input": [{"type": "text", "text": item.text, "text_elements": []}],
            }),
        )
    }

    /// A Codex turn was started (not just a prompt queued while it starts).
    pub(super) fn codex_turn_active(&mut self) -> bool {
        self.codex().turn_active
    }

    pub(super) fn codex_interrupt(&mut self) -> Result<(), String> {
        let codex = self.codex();
        codex.queued.clear();
        let Some(turn) = codex.turn_id.clone() else {
            // The turn's id isn't known yet: interrupt it when it is.
            codex.interrupt_wanted = codex.turn_active;
            return Ok(());
        };
        codex.interrupt_wanted = false;
        let thread = self
            .session_id
            .clone()
            .ok_or("the Codex thread is not open")?;
        self.codex_call(
            Call::Interrupt,
            "turn/interrupt",
            json!({"threadId": thread, "turnId": turn}),
        )
    }

    /// A turn's id arrived: keep it, and send an interrupt asked for before.
    fn codex_turn_id(&mut self, turn: &str, out: &mut Vec<Value>) {
        let codex = self.codex();
        codex.turn_id = Some(clip(turn, 200));
        codex.turn_active = true;
        if codex.interrupt_wanted
            && let Err(e) = self.codex_interrupt()
        {
            out.push(notice("warn", &format!("Codex could not interrupt: {e}")));
        }
    }

    /// Send the next prompt that waited for the thread or the last turn.
    fn codex_next_prompt(&mut self, out: &mut Vec<Value>) {
        if let Some(text) = self.codex().queued.pop_front() {
            self.busy = true;
            if let Err(e) = self.codex_turn(&text) {
                self.codex().turn_active = false;
                out.push(notice("error", &e));
            }
        }
    }

    /// Stop the process: Codex answered with settings perch didn't ask for.
    pub(in crate::server) fn codex_abort(&mut self, why: &str, out: &mut Vec<Value>) {
        self.kill();
        let codex = self.codex();
        codex.ready = false;
        codex.queued.clear();
        codex.turn_active = false;
        out.push(notice("error", why));
    }

    /// Whether a running process has left its fork unconfirmed for too long.
    /// An unconfirmed fork takes no prompts, so it must not wait for ever.
    pub(in crate::server) fn codex_fork_overdue(&mut self, now: std::time::Instant) -> bool {
        if self.codex_fork.is_none() || self.proc.is_none() {
            self.fork_since = None;
            return false;
        }
        now.saturating_duration_since(*self.fork_since.get_or_insert(now)) >= FORK_TIMEOUT
    }

    pub(in crate::server) fn codex_fork_saved(&mut self, saved: bool, out: &mut Vec<Value>) {
        if saved {
            self.codex_fork = None;
            self.strict_codex_resume = true;
            self.codex().ready = true;
            self.codex_read_config();
            self.ask_usage(true);
            self.codex_next_prompt(out);
        } else {
            self.session_id = None;
            out.retain(|event| event["kind"] != "session");
            self.codex_abort(
                "Could not save the verified Codex fork; no prompt was sent.",
                out,
            );
        }
    }

    /// Answer approval `request_id` with the decision `response` (Claude's
    /// shape, see `AgentPane::respond`) as Codex's own value. Codex takes no
    /// reason with a decline; the `decision` event keeps it.
    pub(super) fn codex_respond(
        &mut self,
        request_id: &str,
        response: &Value,
    ) -> Result<(), String> {
        let id = self
            .codex()
            .requests
            .get(request_id)
            .cloned()
            .ok_or("that approval request is not open")?;
        let decision = match str_at(response, "behavior") {
            Some("allow") => match response["updatedPermissions"][0]["type"].as_str() {
                Some("acceptForSession") => "acceptForSession",
                _ => "accept",
            },
            _ => "decline",
        };
        self.send(&json!({"id": id, "result": {"decision": decision}}))?;
        self.codex().requests.remove(request_id);
        Ok(())
    }

    /// Refuse a server request perch doesn't handle.
    fn codex_refuse(&mut self, id: Value, method: &str) {
        let _ = self.send(&json!({
            "id": id,
            "error": {"code": -32601, "message": format!("{method} is not supported by perch")},
        }));
    }

    /// Decline an approval at once, with a notice saying why.
    fn codex_decline(&mut self, id: Value, why: &str) -> Vec<Value> {
        let _ = self.send(&json!({"id": id, "result": {"decision": "decline"}}));
        vec![notice("warn", why)]
    }

    /// Turn one message from the app-server into events.
    pub(super) fn codex_ingest(&mut self, message: Value) -> Vec<Value> {
        let method = str_at(&message, "method").map(str::to_owned);
        match (method, message.get("id").cloned()) {
            (Some(method), Some(id)) if self.codex_fork.is_some() => {
                self.codex_refuse(id, &method);
                Vec::new()
            }
            (Some(_), None) if self.codex_fork.is_some() => Vec::new(),
            (Some(method), Some(id)) => self.codex_request(&method, id, &message["params"]),
            (Some(method), None) => self.codex_notification(&method, &message["params"]),
            (None, Some(id)) => self.codex_response(&id, &message),
            (None, None) => Vec::new(),
        }
    }

    /// A reply to one of perch's requests.
    fn codex_response(&mut self, id: &Value, message: &Value) -> Vec<Value> {
        let Some(call) = id.as_str().and_then(|id| self.codex().calls.remove(id)) else {
            return Vec::new();
        };
        let error = message
            .get("error")
            .map(|e| clip(str_at(e, "message").unwrap_or("request failed"), 2000));
        let result = message.get("result").unwrap_or(&Value::Null);
        let mut out = Vec::new();
        match (call, error) {
            (Call::Initialize, None) => {
                let _ = self.send(&json!({"method": "initialized"}));
                if let Err(e) = self.codex_open_thread() {
                    if self.codex_fork.is_some() {
                        self.codex_abort(&e, &mut out);
                    } else {
                        out.push(notice("error", &e));
                    }
                }
            }
            (Call::Initialize, Some(e)) => {
                let why = format!("Codex refused to start: {e}");
                if self.codex_fork.is_some() {
                    self.codex_abort(&why, &mut out);
                } else {
                    out.push(notice("error", &why));
                }
            }
            (Call::Thread(open), None) => {
                if let Some(why) = self.codex_thread_mismatch(result) {
                    self.codex_abort(&why, &mut out);
                    return out;
                }
                if matches!(open, ThreadOpen::Fork) && !self.codex_fork_matches(result) {
                    self.codex_abort(
                        "Codex could not confirm the requested fork. Upgrade Codex and try again.",
                        &mut out,
                    );
                    return out;
                }
                let thread = &result["thread"];
                if matches!(open, ThreadOpen::Resume)
                    && self.strict_codex_resume
                    && str_at(thread, "id") != self.session_id.as_deref()
                {
                    self.codex_abort(
                        "Codex resumed a different thread; no prompt was sent.",
                        &mut out,
                    );
                    return out;
                }
                // A new thread starts with an empty context.
                if matches!(open, ThreadOpen::Start) {
                    self.meters.new_session();
                    // An old Codex thread's plan is not this one's; one a
                    // handoff brought from another provider stays (#46).
                    if self.plan.as_ref().is_some_and(|p| p.provider == "codex") {
                        self.plan = None;
                    }
                }
                match str_at(thread, "id") {
                    Some(id) if valid_session_id(id) => self.session_id = Some(id.into()),
                    _ => {
                        self.session_id = None;
                        out.push(notice(
                            "error",
                            "Codex reported a thread id perch doesn't accept; the agent can't run",
                        ));
                        return out;
                    }
                }
                self.model = str_at(result, "model").map(|m| clip(m, 100));
                out.push(json!({
                    "kind": "session",
                    "session_id": self.session_id,
                    "model": self.model,
                }));
                if matches!(open, ThreadOpen::Fork) {
                    // The actor must save the verified session ID before
                    // this process can dispatch the replacement or follow-ups.
                    return out;
                }
                self.codex().ready = true;
                self.codex_read_config();
                self.ask_usage(true);
                if let Some(dir) = self.spec.workdir()
                    && let Some(what) = protected_folder(&dir)
                    && self.spec.project_settings
                {
                    out.push(notice(
                        "info",
                        &format!(
                            "Codex runs read-only in {}: it is {what}, so edits there always ask.",
                            dir.display()
                        ),
                    ));
                }
                self.codex_next_prompt(&mut out);
            }
            (Call::Thread(ThreadOpen::Resume), Some(e)) if self.strict_codex_resume => {
                self.codex_abort(&format!("Codex could not resume the fork: {e}"), &mut out);
            }
            (Call::Thread(ThreadOpen::Resume), Some(e)) => {
                let old = self.session_id.take().unwrap_or_default();
                out.push(notice(
                    "warn",
                    &format!("Codex could not resume thread {old} ({e}); starting a new thread."),
                ));
                // A handoff brief written in a new thread would know nothing
                // (#57): its prompt, the only one queued, is dropped.
                if self.brief_writing() {
                    self.codex().queued.clear();
                    self.busy = false;
                    self.brief = None;
                    out.push(json!({"kind": "brief", "state": "failed",
                        "reason": "Codex could not resume the thread, so it has nothing to brief from"}));
                }
                if let Err(e) = self.codex_open_thread() {
                    out.push(notice("error", &e));
                }
            }
            (Call::Thread(ThreadOpen::Fork), Some(e)) => {
                self.codex_abort(&format!("Codex could not fork the thread: {e}"), &mut out);
            }
            (Call::Thread(ThreadOpen::Start), Some(e)) => {
                self.busy = false;
                self.codex().queued.clear();
                out.push(notice(
                    "error",
                    &format!("Codex could not start a thread: {e}"),
                ));
            }
            (Call::Turn, None) => {
                if let Some(turn) = str_at(&result["turn"], "id") {
                    self.codex_turn_id(turn, &mut out);
                }
            }
            (Call::Turn, Some(e)) if self.codex().turn_id.is_some() => {
                // A turn still runs: the pane stays busy until it completes.
                out.push(notice(
                    "warn",
                    &format!("Codex did not take the prompt: {e}"),
                ));
            }
            (Call::Turn, Some(e)) => {
                self.busy = false;
                let codex = self.codex();
                codex.turn_active = false;
                codex.interrupt_wanted = false;
                out.push(json!({
                    "kind": "turn_end",
                    "subtype": "failed",
                    "is_error": true,
                    "text": e,
                    "duration_ms": null,
                    "cost_usd": null,
                }));
                self.codex_next_prompt(&mut out);
            }
            (Call::Config, None) => {
                let config = &result["config"];
                // `body_after_prefix` counts only part of the context, so it
                // says nothing about where the meter stands.
                let scope = &config["model_auto_compact_token_limit_scope"];
                let limit = meters::tokens(&config["model_auto_compact_token_limit"])
                    .filter(|n| *n > 0 && (scope.is_null() || scope == "total"));
                self.codex().compact_limit = limit;
                self.codex_compact_at();
            }
            // Only the compaction point is missing then.
            (Call::Config, Some(_)) => {}
            (Call::Limits, None) => {
                self.usage_report = usage::codex_report(result);
                self.codex_limits_answered();
            }
            // A Codex without the request: no usage to show.
            (Call::Limits, Some(_)) => self.codex_limits_answered(),
            (Call::ResetCredit, None) => {
                let outcome = str_at(result, "outcome").unwrap_or("unknown");
                self.reset_answer = Some(Ok(clip(outcome, 40)));
                self.ask_usage(true);
            }
            (Call::ResetCredit, Some(e)) => {
                self.reset_answer = Some(Err(clip(&e, 300)));
            }
            (Call::Steer(_), None) => {}
            (Call::Steer(item), Some(e)) => {
                // Back at the head of the queue: it goes out as the next turn.
                if self.queue.len() < super::super::queue::MAX_QUEUE {
                    self.queue.insert(0, item);
                }
                out.push(notice(
                    "warn",
                    &format!(
                        "Codex did not take the message into the turn ({e}); it is queued again"
                    ),
                ));
            }
            (Call::Interrupt, None) => {}
            (Call::Interrupt, Some(e)) => {
                out.push(notice("warn", &format!("Codex could not interrupt: {e}")));
            }
        }
        out
    }

    /// Ask where the plan stands and how many reset credits there are (#65).
    /// One read is out at a time: asking during it repeats it once answered,
    /// and one never answered is forgotten after `ASK_EVERY_MS`.
    pub(in crate::server) fn codex_read_limits(&mut self) {
        if !self.codex().ready {
            return;
        }
        let at = crate::server::agent_panes::now_ms();
        let codex = self.codex();
        if let Some((id, sent)) = codex.limits.take() {
            if at < sent + usage::ASK_EVERY_MS {
                codex.limits = Some((id, sent));
                codex.limits_again = true;
                return;
            }
            codex.calls.remove(&id);
        }
        codex.limits_again = false;
        let params = json!({"excludeResetCreditDetails": true});
        if self
            .codex_call(Call::Limits, "account/rateLimits/read", params)
            .is_ok()
        {
            let codex = self.codex();
            codex.limits = Some((format!("perch-{}", codex.next_id), at));
        }
    }

    fn codex_limits_answered(&mut self) {
        let codex = self.codex();
        codex.limits = None;
        if std::mem::take(&mut codex.limits_again) {
            self.codex_read_limits();
        }
    }

    /// Spend one of the account's reset credits (#65). The same `key` is one
    /// attempt: Codex never spends twice for it.
    pub fn codex_reset_limits(&mut self, key: &str) -> Result<(), String> {
        if !self.codex().ready || !self.running() {
            return Err("this Codex agent is not running".into());
        }
        self.codex_call(
            Call::ResetCredit,
            "account/rateLimitResetCredit/consume",
            json!({"idempotencyKey": key}),
        )
    }

    /// Ask for the effective config, for the configured compaction limit.
    fn codex_read_config(&mut self) {
        let mut params = json!({"includeLayers": false});
        if let Some(dir) = self.spec.workdir() {
            params["cwd"] = dir.to_string_lossy().into();
        }
        let _ = self.codex_call(Call::Config, "config/read", params);
    }

    /// Where Codex compacts, when known: the configured limit, as long as it
    /// is under 90% of the reported window (above that Codex uses its own
    /// bound). Its built-in default is not reported, so nothing is shown then.
    fn codex_compact_at(&mut self) {
        let limit = self.codex().compact_limit;
        self.meters.compact_at = limit.filter(|limit| {
            self.meters
                .context_window
                .is_some_and(|window| *limit <= window / 10 * 9)
        });
    }

    /// `thread/tokenUsage/updated` (0.166 schema): `tokenUsage.last` is the
    /// newest model request, so its `totalTokens` is the context;
    /// `tokenUsage.total` sums the thread; `modelContextWindow` may be null.
    /// Codex reports no cost.
    fn codex_token_usage(&mut self, params: &Value) {
        if str_at(params, "threadId") != self.session_id.as_deref() {
            return;
        }
        let usage = &params["tokenUsage"];
        if let Some(used) = meters::tokens(&usage["last"]["totalTokens"]) {
            self.meters.context_tokens = Some(used);
        }
        if let Some(total) = meters::tokens(&usage["total"]["totalTokens"]) {
            self.meters.total_tokens = Some(total);
        }
        self.meters.context_window =
            meters::tokens(&usage["modelContextWindow"]).filter(|w| *w > 0);
        self.codex_compact_at();
    }

    /// A compaction finished. Codex gives no sizes with it: `pre` is the last
    /// reading before it, and a reading that changed while it ran is the one
    /// after. Otherwise the context is unknown until the next report. Codex
    /// doesn't say whether it was automatic.
    fn codex_compacted(&mut self) -> Value {
        let now = self.meters.context_tokens;
        let pre = self.codex().compacting.take().unwrap_or(now);
        let post = now.filter(|_| now != pre);
        self.meters.compacted(None, pre, post)
    }

    /// Older providers may ignore lastTurnId. Verify the boundary and the
    /// new thread before accepting a session ID or sending any queued input.
    fn codex_fork_matches(&self, result: &Value) -> bool {
        let Some(point) = &self.codex_fork else {
            return false;
        };
        let thread = &result["thread"];
        let last = thread["turns"].as_array().and_then(|turns| turns.last());
        str_at(thread, "id").is_some_and(|id| valid_session_id(id) && id != point.thread)
            && str_at(thread, "forkedFromId") == Some(point.thread.as_str())
            && str_at(result, "cwd").is_some_and(|cwd| {
                self.spec.workdir().is_some_and(|expected| {
                    let actual = Path::new(cwd);
                    actual == expected
                        || actual.canonicalize().is_ok_and(|actual| {
                            expected
                                .canonicalize()
                                .is_ok_and(|expected| expected == actual)
                        })
                })
            })
            && last.is_some_and(|last| {
                str_at(last, "id") == Some(point.turn.as_str())
                    && str_at(last, "status") == Some("completed")
            })
    }

    /// Why an answer opening a thread can't be used: Codex runs
    /// the thread with another approval policy, sandbox or reviewer than
    /// perch sent (or one perch never sends).
    fn codex_thread_mismatch(&mut self, result: &Value) -> Option<String> {
        let (approval, sandbox) = self.codex().sent?;
        let got_approval = &result["approvalPolicy"];
        let got_sandbox = str_at(&result["sandbox"], "type");
        let got_reviewer = str_at(result, "approvalsReviewer");
        let ok = got_approval.as_str() == Some(approval)
            && got_sandbox == Some(reported_sandbox(sandbox))
            && matches!(got_sandbox, Some("readOnly" | "workspaceWrite"))
            && got_reviewer == Some("user");
        (!ok).then(|| {
            format!(
                "Codex opened the thread with other settings than perch asked for (approval {}, \
                 sandbox {}, reviewer {}; asked {approval}, {sandbox}, user), so perch stopped it. \
                 Check your Codex config.",
                clip(&got_approval.to_string(), 100),
                clip(got_sandbox.unwrap_or("?"), 100),
                clip(got_reviewer.unwrap_or("?"), 100),
            )
        })
    }

    /// A request from the app-server: an approval, or something perch refuses.
    fn codex_request(&mut self, method: &str, id: Value, params: &Value) -> Vec<Value> {
        let Some(key) = request_key(self.generation, &id) else {
            self.codex_refuse(id, method);
            return Vec::new();
        };
        if self.codex().requests.contains_key(&key)
            || self.pending.iter().any(|p| p.meta.request_id == key)
        {
            return self.codex_duplicate(id, &key);
        }
        let item = str_at(params, "itemId").map(|s| clip(s, 200));
        let reason = str_at(params, "reason").map(|s| clip(s, MAX_TEXT));
        let (tool_name, input, needs_review) = match method {
            "item/commandExecution/requestApproval" => {
                let unknown: Vec<&str> = params
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(k, v)| !v.is_null() && !COMMAND_FIELDS.contains(&k.as_str()))
                    .map(|(k, _)| k.as_str())
                    .collect();
                if !unknown.is_empty() {
                    let fields = clip(&unknown.join(", "), 200);
                    return self.codex_decline(
                        id,
                        &format!("Declined a Codex command: it came with fields perch can't show ({fields})."),
                    );
                }
                let Some(command) = str_at(params, "command").filter(|c| !c.trim().is_empty())
                else {
                    return self.codex_decline(
                        id,
                        "Declined a Codex command approval without a command to show.",
                    );
                };
                let cwd = str_at(params, "cwd");
                let mut input = json!({"command": command, "cwd": cwd});
                let mut review = cwd.is_some_and(|c| !self.codex_in_folder(c));
                if let Some(kind) = params
                    .get("kind")
                    .filter(|k| !k.is_null() && *k != "command")
                {
                    input["kind"] = kind.clone();
                    review = true;
                }
                if let Some(network) = params
                    .get("networkApprovalContext")
                    .filter(|v| !v.is_null())
                {
                    input["network"] = network.clone();
                    review = true;
                }
                ("shell", input, review)
            }
            "item/fileChange/requestApproval" => {
                if let Some(root) = params.get("grantRoot").filter(|v| !v.is_null()) {
                    // Write access under a root for the rest of the session
                    // is more than any change perch can show.
                    let root = clip(root.as_str().unwrap_or("?"), 500);
                    return self.codex_decline(
                        id,
                        &format!("Declined a Codex file change that also asked for write access under {root} for the rest of the session."),
                    );
                }
                let changes = item
                    .as_deref()
                    .and_then(|item| self.codex().changes.get(item).cloned());
                let Some(changes) = changes else {
                    // Approving changes nobody has seen would be blind.
                    return self.codex_decline(
                        id,
                        "Declined a Codex file change: perch did not receive the changes to show for review.",
                    );
                };
                // The one-line summary names files, never the diff.
                ("apply_patch", json!({"changes": changes}), true)
            }
            _ => {
                self.codex_refuse(id, method);
                return vec![notice(
                    "warn",
                    &format!(
                        "Refused a Codex request perch doesn't support: {}",
                        clip(method, 100)
                    ),
                )];
            }
        };
        self.codex().requests.insert(key.clone(), id);
        let request = json!({
            "tool_name": tool_name,
            "tool_use_id": item,
            "description": reason,
            "input": input,
            "permission_suggestions": [{"type": "acceptForSession", "destination": "session"}],
            "needs_review": needs_review,
        });
        let events = self.permission(key.clone(), &request);
        if !self.pending.iter().any(|p| p.meta.request_id == key) {
            // Denied at once (too many open, input too long): already answered.
            self.codex().requests.remove(&key);
        }
        events
    }

    /// A second request with the id of one still open: refuse it, and drop
    /// the first too, since an answer could no longer tell them apart.
    fn codex_duplicate(&mut self, id: Value, key: &str) -> Vec<Value> {
        let _ = self.send(&json!({
            "id": id,
            "error": {"code": -32600, "message": "duplicate request id"},
        }));
        self.codex().requests.remove(key);
        let mut out = vec![notice(
            "warn",
            "Codex sent a second request with the id of an open one; perch refused it and closed both.",
        )];
        if let Some(i) = self.pending.iter().position(|p| p.meta.request_id == key) {
            self.pending.remove(i);
            out.push(json!({"kind": "decision", "request_id": key, "behavior": "lost"}));
        }
        out
    }

    /// Whether `cwd` is the agent's own folder (as given or resolved).
    fn codex_in_folder(&self, cwd: &str) -> bool {
        let Some(dir) = self.spec.workdir() else {
            return false;
        };
        let cwd = Path::new(cwd);
        cwd == dir || cwd.canonicalize().ok() == dir.canonicalize().ok()
    }

    fn codex_notification(&mut self, method: &str, params: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        match method {
            "turn/started" => {
                let turn = str_at(&params["turn"], "id");
                if self.session_id.is_some()
                    && str_at(params, "threadId") == self.session_id.as_deref()
                    && self.codex().turn_active
                    && let Some(turn) = turn.filter(|id| valid_session_id(id))
                    && self
                        .codex_running_turn()
                        .is_none_or(|active| active == turn)
                {
                    self.busy = true;
                    self.codex_turn_id(turn, &mut out);
                }
            }
            "turn/completed" => {
                let turn = &params["turn"];
                let turn_id = str_at(turn, "id");
                if self.session_id.is_none()
                    || str_at(params, "threadId") != self.session_id.as_deref()
                    || !self.codex().turn_active
                    || self
                        .codex_running_turn()
                        .is_some_and(|active| Some(active) != turn_id)
                {
                    return out;
                }
                // A fork anchor names a finished user turn in its provider
                // leg. Internal brief generation isn't a selectable reply.
                let fork_point = match (self.session_id.as_deref(), turn_id) {
                    (Some(thread), Some(id))
                        if valid_session_id(id)
                            && str_at(turn, "status") == Some("completed")
                            && self.codex_running_turn() == Some(id)
                            && !self.brief_writing() =>
                    {
                        Some(json!({ "thread": thread, "turn": id }))
                    }
                    _ => None,
                };
                self.busy = false;
                let codex = self.codex();
                codex.turn_id = None;
                codex.turn_active = false;
                codex.interrupt_wanted = false;
                codex.changes.clear();
                let status = str_at(turn, "status").unwrap_or("completed");
                let error = &turn["error"];
                let mut event = json!({
                    "kind": "turn_end",
                    "subtype": clip(status, 100),
                    "is_error": status == "failed",
                    "text": str_at(error, "message").map(|s| clip(s, MAX_TEXT)),
                    "duration_ms": turn.get("durationMs").and_then(Value::as_u64),
                    "cost_usd": null,
                });
                // Which error it was (e.g. a usage limit), for a later handoff.
                let info = error.get("codexErrorInfo").filter(|v| !v.is_null());
                if let Some(info) = info {
                    event["error_info"] = clip_json(info, 1024);
                }
                if let Some(point) = fork_point {
                    event["codex_turn"] = point;
                }
                out.push(event);
                // The plan's usage limit (`CodexErrorInfo::usageLimitExceeded`
                // in the 0.166 schema): offer to continue elsewhere (#55).
                if info.and_then(Value::as_str) == Some("usageLimitExceeded") {
                    out.push(self.limit_event("usageLimitExceeded", None));
                    self.ask_usage(true);
                } else {
                    self.ask_usage(false);
                }
                self.codex_next_prompt(&mut out);
            }
            "item/started" => out.extend(self.codex_item(&params["item"], false)),
            "item/completed" => out.extend(self.codex_item(&params["item"], true)),
            "item/fileChange/patchUpdated" => {
                if let Some(item) = str_at(params, "itemId") {
                    let changes = params["changes"].clone();
                    self.codex_keep_changes(item, changes);
                }
            }
            "serverRequest/resolved" => {
                // Resolved without perch's answer (e.g. the turn ended).
                if let Some(key) = params
                    .get("requestId")
                    .and_then(|id| request_key(self.generation, id))
                    && let Some(i) = self.pending.iter().position(|p| p.meta.request_id == key)
                {
                    self.pending.remove(i);
                    self.codex().requests.remove(&key);
                    out.push(json!({"kind": "decision", "request_id": key, "behavior": "lost"}));
                }
            }
            "error" => {
                let text = str_at(&params["error"], "message").unwrap_or("Codex reported an error");
                let level = if params["willRetry"] == true {
                    "warn"
                } else {
                    "error"
                };
                out.push(notice(level, text));
            }
            "warning" => {
                out.push(notice("warn", str_at(params, "message").unwrap_or("")));
            }
            "configWarning" => {
                out.push(notice("warn", str_at(params, "summary").unwrap_or("")));
            }
            "thread/tokenUsage/updated" => self.codex_token_usage(params),
            // The agent's todo list (#46), of this thread only.
            "turn/plan/updated" if str_at(params, "threadId") == self.session_id.as_deref() => {
                if let Some(plan) =
                    super::plan::from_codex(params, crate::server::agent_panes::now_ms())
                {
                    super::plan::replace(&mut self.plan, plan);
                }
            }
            "account/rateLimits/updated" => self.usage_report = usage::codex_update(params),
            // Deprecated for the `contextCompaction` item.
            "thread/compacted" if !self.codex().compaction_items => {
                out.push(self.codex_compacted());
            }
            _ => {}
        }
        out
    }

    /// Keep an item's changes for its approval. Changes too large to review
    /// are not kept (and older ones of the item dropped), so their approval
    /// is declined as blind.
    fn codex_keep_changes(&mut self, item: &str, changes: Value) {
        let codex = self.codex();
        let item = clip(item, 200);
        if changes.to_string().len() > MAX_PERMISSION_INPUT {
            codex.changes.remove(&item);
            return;
        }
        if codex.changes.len() >= MAX_ITEMS && !codex.changes.contains_key(&item) {
            return;
        }
        codex.changes.insert(item, changes);
    }

    /// An item started or completed: tool calls become `tool_use` when they
    /// start and `tool_result` when they end; messages and reasoning when done.
    fn codex_item(&mut self, item: &Value, done: bool) -> Vec<Value> {
        let id = str_at(item, "id").map(|s| clip(s, 200));
        let tool_use = |name: &str, input: Value| {
            json!({
                "kind": "tool_use",
                "tool_use_id": id,
                "name": clip(name, 200),
                "input": clip_json(&input, MAX_INPUT_JSON),
            })
        };
        let tool_result = |is_error: bool, text: &str| {
            json!({
                "kind": "tool_result",
                "tool_use_id": id,
                "is_error": is_error,
                "text": clip(text, MAX_TEXT),
            })
        };
        let kind = str_at(item, "type").unwrap_or("");
        match (kind, done) {
            ("agentMessage", true) => {
                let text = str_at(item, "text").unwrap_or("");
                if text.is_empty() {
                    return Vec::new();
                }
                vec![json!({"kind": "text", "text": clip(text, MAX_TEXT)})]
            }
            ("reasoning", true) => {
                let summary: Vec<&str> = item["summary"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let text = summary.join("\n\n");
                if text.trim().is_empty() {
                    return Vec::new();
                }
                vec![json!({"kind": "reasoning", "text": clip(&text, MAX_TEXT)})]
            }
            ("commandExecution", false) => vec![tool_use(
                "shell",
                json!({"command": str_at(item, "command").unwrap_or(""), "cwd": str_at(item, "cwd")}),
            )],
            ("commandExecution", true) => {
                let status = str_at(item, "status").unwrap_or("");
                let code = item["exitCode"].as_i64();
                let mut text = str_at(item, "aggregatedOutput").unwrap_or("").to_string();
                if status == "declined" && text.is_empty() {
                    text = "declined".into();
                } else if let Some(code) = code.filter(|c| *c != 0) {
                    text.push_str(&format!("\n(exit code {code})"));
                }
                vec![tool_result(
                    status != "completed" || code.is_some_and(|c| c != 0),
                    &text,
                )]
            }
            ("fileChange", false) => {
                let changes = item["changes"].clone();
                if let Some(item) = &id {
                    self.codex_keep_changes(item, changes.clone());
                }
                vec![tool_use("apply_patch", json!({"changes": changes}))]
            }
            ("fileChange", true) => {
                let status = str_at(item, "status").unwrap_or("");
                if let Some(item) = &id {
                    self.codex().changes.remove(item);
                }
                let paths: Vec<&str> = item["changes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| str_at(c, "path"))
                    .collect();
                vec![tool_result(
                    status != "completed",
                    &format!("{status}: {}", paths.join(", ")),
                )]
            }
            ("mcpToolCall", false) => vec![tool_use(
                &format!(
                    "mcp__{}__{}",
                    str_at(item, "server").unwrap_or("?"),
                    str_at(item, "tool").unwrap_or("?")
                ),
                item["arguments"].clone(),
            )],
            ("mcpToolCall", true) => match str_at(&item["error"], "message") {
                Some(error) => vec![tool_result(true, error)],
                None => vec![tool_result(
                    false,
                    &result_text(item["result"].get("content")),
                )],
            },
            ("dynamicToolCall", false) => vec![tool_use(
                str_at(item, "tool").unwrap_or("tool"),
                item["arguments"].clone(),
            )],
            ("dynamicToolCall", true) => {
                let text: Vec<&str> = item["contentItems"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| str_at(c, "text"))
                    .collect();
                vec![tool_result(item["success"] == false, &text.join("\n"))]
            }
            ("webSearch", true) => vec![tool_use(
                "web_search",
                json!({"query": str_at(item, "query").unwrap_or("")}),
            )],
            ("contextCompaction", false) => {
                let before = self.meters.context_tokens;
                let codex = self.codex();
                codex.compaction_items = true;
                codex.compacting = Some(before);
                Vec::new()
            }
            ("contextCompaction", true) => {
                self.codex().compaction_items = true;
                vec![self.codex_compacted()]
            }
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::AgentDecision;

    fn spec() -> AgentSpec {
        AgentSpec {
            provider: "codex".into(),
            program: vec!["codex".into()],
            cwd: None,
            env: Vec::new(),
            model: None,
            effort: None,
            permission_mode: "default".into(),
            chosen_mode: false,
            project_settings: true,
        }
    }

    #[test]
    fn presets_carry_only_the_program_and_a_known_mode() {
        assert!(spec().validate().is_ok());
        for arg in [
            "--dangerously-bypass-approvals-and-sandbox",
            "-c",
            "--config=approval_policy=\"never\"",
            "--enable",
            "--listen",
            "app-server",
        ] {
            let mut s = spec();
            s.program.push(arg.into());
            assert!(s.validate().is_err(), "{arg} was accepted");
        }
        for mode in [
            "never",
            "danger-full-access",
            "bypassPermissions",
            "acceptEdits",
        ] {
            let mut s = spec();
            s.permission_mode = mode.into();
            assert!(s.validate().is_err(), "{mode} was accepted");
        }
        for mode in CODEX_MODES {
            let (approval, sandbox) = policy(mode);
            assert_ne!(approval, "never");
            assert_ne!(sandbox, "danger-full-access");
        }
    }

    #[test]
    fn untrusted_folders_mark_every_parent_untrusted() {
        let dir = std::env::temp_dir();
        let mut s = spec();
        s.cwd = Some(dir.clone());
        assert_eq!(s.argv(None), ["codex", "app-server"]);
        s.project_settings = false;
        let argv = s.argv(Some("ignored"));
        assert_eq!(argv[..3], ["codex", "app-server", "-c"]);
        assert!(argv[3].starts_with("projects={"), "{}", argv[3]);
        assert!(
            argv[3].contains("\"/\"={trust_level=\"untrusted\"}"),
            "{}",
            argv[3]
        );
        let quoted = toml_string(&dir.to_string_lossy());
        assert!(argv[3].contains(&format!("{quoted}={{trust_level=\"untrusted\"}}")));
        assert_eq!(toml_string("a\"b\\c\n"), "\"a\\\"b\\\\c\\u000A\"");
    }

    fn agent() -> AgentPane {
        let mut a = AgentPane::new("c".into(), spec());
        a.codex = Some(Codex::default());
        a
    }

    #[test]
    fn completed_turn_records_a_fork_point_only_for_the_active_thread_and_turn() {
        for status in ["completed", "interrupted", "failed"] {
            let mut agent = agent();
            agent.session_id = Some("thread_1".into());
            agent.codex().turn_active = true;
            let turn_started = |thread, turn| {
                json!({
                    "method": "turn/started",
                    "params": {"threadId": thread, "turn": {"id": turn}},
                })
            };
            let turn_completed = |thread, turn| {
                json!({
                    "method": "turn/completed",
                    "params": {"threadId": thread, "turn": {"id": turn, "status": status}},
                })
            };
            agent.ingest(turn_started("thread_2", "turn_2"));
            assert!(agent.codex_running_turn().is_none());
            agent.ingest(turn_started("thread_1", "turn_1"));
            agent.ingest(turn_started("thread_1", "turn_2"));
            assert_eq!(agent.codex_running_turn(), Some("turn_1"));
            for (thread, turn) in [("thread_2", "turn_1"), ("thread_1", "turn_2")] {
                assert!(agent.ingest(turn_completed(thread, turn)).is_empty());
                assert!(agent.busy);
                assert_eq!(agent.codex_running_turn(), Some("turn_1"));
            }
            let events = agent.ingest(turn_completed("thread_1", "turn_1"));
            assert_eq!(events[0]["kind"], "turn_end");
            let point =
                (status == "completed").then(|| json!({"thread": "thread_1", "turn": "turn_1"}));
            assert_eq!(events[0].get("codex_turn"), point.as_ref());
            assert!(
                agent
                    .ingest(turn_completed("thread_1", "turn_1"))
                    .is_empty()
            );
        }
    }

    #[test]
    fn forks_only_open_after_the_provider_confirms_the_requested_history() {
        let cwd = std::env::current_dir().unwrap();
        let reply = json!({
            "thread": {
                "id": "copy",
                "forkedFromId": "source",
                "turns": [{"id": "selected", "status": "completed"}],
            },
            "cwd": cwd,
            "approvalPolicy": "on-request",
            "approvalsReviewer": "user",
            "sandbox": {"type": "workspaceWrite"},
        });

        for (path, bad) in [
            (Some("/thread/id"), json!("source")),
            (Some("/thread/forkedFromId"), json!(null)),
            (
                Some("/thread/turns"),
                json!([{"id": "selected", "status": "completed"}, {"id": "later"}]),
            ),
            (Some("/thread/turns"), json!([])),
            (Some("/thread/turns/0/status"), json!("inProgress")),
            (Some("/sandbox/type"), json!("dangerFullAccess")),
            (Some("/cwd"), json!("/")),
            (None, Value::Null),
        ] {
            let mut agent = agent();
            agent.spec.cwd = Some(cwd.clone());
            agent.codex_fork = Some(crate::server::agent::CodexForkPoint {
                thread: "source".into(),
                turn: "selected".into(),
            });
            agent.codex().sent = Some(("on-request", "workspace-write"));
            agent
                .codex()
                .calls
                .insert("fork".into(), Call::Thread(ThreadOpen::Fork));
            let mut result = reply.clone();
            if let Some(path) = path {
                *result.pointer_mut(path).unwrap() = bad;
                agent.codex().queued.push_back("replacement".into());
            }

            let mut events = agent.ingest(json!({"id": "fork", "result": result}));
            assert!(!agent.codex_ready(), "{path:?}");
            if path.is_none() {
                assert!(agent.codex_fork.is_some());
                agent.codex_fork_saved(true, &mut events);
                assert!(agent.codex_ready());
            }
            assert!(agent.codex().queued.is_empty(), "{path:?}");
            if path.is_none() {
                assert!(agent.codex_fork.is_none());
                assert_eq!(agent.session_id.as_deref(), Some("copy"));
                assert_eq!(events[0]["kind"], "session");
            } else {
                assert!(agent.codex_fork.is_some());
                assert!(agent.session_id.is_none());
                assert_eq!(events[0]["level"], "error");
            }
        }
    }

    #[test]
    fn approvals_become_permission_requests_answered_with_codex_values() {
        let mut a = agent();
        let events = a.ingest(json!({
            "id": 7, "method": "item/commandExecution/requestApproval",
            "params": {"kind": "command", "threadId": "t", "turnId": "u", "itemId": "call_1",
                       "startedAtMs": 1, "environmentId": null, "command": "ls -la", "cwd": "/w",
                       "reason": "list files"},
        }));
        assert_eq!(events[0]["kind"], "permission");
        assert_eq!(events[0]["request_id"], "0:7");
        assert_eq!(events[0]["tool_name"], "shell");
        assert_eq!(events[0]["input"]["command"], "ls -la");
        assert_eq!(events[0]["description"], "list files");
        assert_eq!(events[0]["suggestions"][0]["type"], "acceptForSession");
        // Only an open request id of this agent, and the item it belongs to.
        assert!(
            a.answer("0:8", None, AgentDecision::Allow, None, None, true)
                .is_err()
        );
        assert!(
            a.answer("0:7", Some("other"), AgentDecision::Allow, None, None, true)
                .is_err()
        );
        assert_eq!(a.codex.as_ref().unwrap().requests["0:7"], json!(7));
        // Requests perch doesn't handle are refused, not held.
        let refused =
            a.ingest(json!({"id": 9, "method": "item/permissions/requestApproval", "params": {}}));
        assert_eq!(refused[0]["kind"], "notice");
        assert_eq!(a.pending.len(), 1);
    }

    fn command_ask(a: &mut AgentPane, id: Value, extra: Value) -> Vec<Value> {
        let mut params = json!({"threadId": "t", "turnId": "u", "itemId": "call_1",
                                "startedAtMs": 1, "command": "ls", "cwd": "/w"});
        for (k, v) in extra.as_object().unwrap() {
            params[k] = v.clone();
        }
        a.ingest(
            json!({"id": id, "method": "item/commandExecution/requestApproval", "params": params}),
        )
    }

    #[test]
    fn command_approvals_show_everything_or_are_declined() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let mut a = agent();
        a.spec.cwd = Some(dir.clone());
        let here = json!({"cwd": dir.display().to_string()});
        // In the agent's folder, a one-line command can be allowed from its summary.
        let events = command_ask(&mut a, json!(1), here.clone());
        assert_eq!(events[0]["needs_review"], false, "{events:?}");
        // Another folder, network access or input to a running terminal need the full view.
        for (id, extra) in [
            (2, json!({"cwd": "/etc"})),
            (
                3,
                json!({"networkApprovalContext": {"host": "example.com", "protocol": "https"}}),
            ),
            (4, json!({"kind": "writeStdin"})),
        ] {
            let mut extra = extra;
            if extra.get("cwd").is_none() {
                extra["cwd"] = here["cwd"].clone();
            }
            let events = command_ask(&mut a, json!(id), extra);
            assert_eq!(events[0]["needs_review"], true, "{events:?}");
        }
        assert_eq!(a.pending[2].meta.input["network"]["host"], "example.com");
        // No command, or a field perch can't show: declined at once.
        for (id, extra) in [
            (5, json!({"command": null})),
            (6, json!({"command": ["rm", "-rf", "/"]})),
            (7, json!({"command": "  "})),
            (8, json!({"additionalPermissions": {"fileSystem": "write"}})),
        ] {
            let events = command_ask(&mut a, json!(id), extra);
            assert_eq!(events[0]["kind"], "notice", "{id}: {events:?}");
            assert_eq!(events[0]["level"], "warn");
        }
        assert_eq!(a.pending.len(), 4);
        assert!(!a.codex.as_ref().unwrap().requests.contains_key("0:8"));
    }

    #[test]
    fn request_ids_never_alias_and_duplicates_are_refused() {
        let mut a = agent();
        command_ask(&mut a, json!(7), json!({}));
        command_ask(&mut a, json!("7"), json!({}));
        assert_eq!(a.pending.len(), 2, "7 and \"7\" are two requests");
        assert_eq!(a.pending[1].meta.request_id, "0:s:7");
        // The same id again: refused, and the open one closed with it.
        let events = command_ask(&mut a, json!(7), json!({"command": "rm -rf ~"}));
        assert_eq!(events[0]["kind"], "notice");
        assert_eq!(events[1]["behavior"], "lost");
        assert_eq!(a.pending.len(), 1);
        assert!(!a.codex.as_ref().unwrap().requests.contains_key("0:7"));
        assert!(
            a.answer("0:7", None, AgentDecision::Allow, None, None, true)
                .is_err()
        );
    }

    #[test]
    fn an_answer_for_an_earlier_process_never_reaches_a_later_one() {
        let mut a = agent();
        command_ask(&mut a, json!(7), json!({}));
        let old = a.pending[0].meta.request_id.clone();
        // The process exits (its requests are lost) and a new one starts:
        // Codex numbers its requests from the start again.
        a.pending.clear();
        a.generation += 1;
        a.codex = Some(Codex::default());
        command_ask(&mut a, json!(7), json!({"command": "rm -rf ~"}));
        let new = a.pending[0].meta.request_id.clone();
        assert_ne!(old, new);
        assert!(
            a.answer(&old, None, AgentDecision::Allow, None, None, true)
                .is_err()
        );
        assert_eq!(a.pending.len(), 1, "the new request is still open");
        assert_eq!(a.pending[0].meta.request_id, new);
        assert!(a.codex.as_ref().unwrap().requests.contains_key(&new));
    }

    fn file_change(a: &mut AgentPane, item: &str, changes: &Value) {
        a.ingest(json!({"method": "item/started", "params": {
            "item": {"type": "fileChange", "id": item, "changes": changes, "status": "inProgress"},
            "threadId": "t", "turnId": "u", "startedAtMs": 1}}));
    }

    fn file_ask(a: &mut AgentPane, id: &str, item: &str, extra: Value) -> Vec<Value> {
        let mut params = json!({"threadId": "t", "turnId": "u", "itemId": item, "startedAtMs": 1});
        for (k, v) in extra.as_object().unwrap() {
            params[k] = v.clone();
        }
        a.ingest(json!({"id": id, "method": "item/fileChange/requestApproval", "params": params}))
    }

    #[test]
    fn file_changes_are_shown_whole_and_never_approved_blind() {
        let mut a = agent();
        // Even a one-line change to one file: the summary names the file, not the diff.
        let change = json!([{"path": "/w/a.txt", "kind": {"type": "add"}, "diff": "x"}]);
        file_change(&mut a, "p1", &change);
        let events = file_ask(&mut a, "r1", "p1", json!({}));
        assert_eq!(events[0]["input"]["changes"], change);
        assert_eq!(events[0]["needs_review"], true);
        assert_eq!(events[0]["suggestions"][0]["type"], "acceptForSession");
        assert!(
            a.answer("0:s:r1", None, AgentDecision::Allow, None, None, false)
                .is_err()
        );
        // Write access under a root for the session is declined at once.
        file_change(&mut a, "p2", &change);
        let root = file_ask(&mut a, "r2", "p2", json!({"grantRoot": "/"}));
        assert_eq!(root[0]["kind"], "notice");
        assert!(
            root[0]["text"]
                .as_str()
                .unwrap()
                .contains("write access under /")
        );
        // Changes perch never saw, or too large to review, are declined at once.
        let blind = file_ask(&mut a, "r3", "unknown", json!({}));
        assert_eq!(blind[0]["kind"], "notice");
        let huge = json!([{"path": "/w/b", "kind": {"type": "add"},
                           "diff": "+x".repeat(MAX_PERMISSION_INPUT)}]);
        file_change(&mut a, "p4", &huge);
        let big = file_ask(&mut a, "r4", "p4", json!({}));
        assert_eq!(big[0]["kind"], "notice", "{big:?}");
        // A small change replaced by a huge patch update is not kept either.
        file_change(&mut a, "p5", &change);
        a.ingest(json!({"method": "item/fileChange/patchUpdated",
                        "params": {"itemId": "p5", "changes": huge}}));
        assert_eq!(file_ask(&mut a, "r5", "p5", json!({}))[0]["kind"], "notice");
        assert_eq!(a.pending.len(), 1);
    }

    #[test]
    fn only_a_codex_patch_is_summarized_as_files() {
        use super::super::{summary, summary_whole};
        let changes = json!({"changes": [{"path": "/w/a", "diff": "+x"}]});
        assert_eq!(summary("apply_patch", &changes), "edit /w/a");
        assert!(!summary_whole("apply_patch", &changes));
        // Another tool's `changes` is not hidden behind a file list.
        assert!(summary("mcp__x__apply", &changes).contains("diff"));
        assert!(summary_whole(
            "shell",
            &json!({"command": "ls", "cwd": "/w"})
        ));
        assert!(!summary_whole(
            "Bash",
            &json!({"command": "ls", "dangerouslyDisableSandbox": true})
        ));
        assert!(summary_whole(
            "Bash",
            &json!({"command": "ls", "description": "list"})
        ));
        assert!(!summary_whole(
            "Grep",
            &json!({"path": "/w", "pattern": "secret"})
        ));
    }

    #[test]
    fn sandbox_is_read_only_in_untrusted_and_protected_folders() {
        let dir = std::env::temp_dir().canonicalize().unwrap();
        let mut a = agent();
        a.spec.cwd = Some(dir.clone());
        a.spec.project_settings = false;
        assert_eq!(a.codex_policy(), ("on-request", "read-only"));
        a.spec.project_settings = true;
        assert_eq!(a.codex_policy(), ("on-request", "workspace-write"));
        a.spec.permission_mode = "untrusted".into();
        assert_eq!(a.codex_policy(), ("untrusted", "workspace-write"));
        a.spec.cwd = None;
        assert_eq!(a.codex_policy().1, "read-only");
        // Home, `/`, and any folder holding or inside perch's or Codex's own.
        let home = dir.join("home");
        let guarded = [home.join(".config/perch"), home.join(".codex")];
        assert!(protected_in(Path::new("/"), Some(&home), &guarded).is_some());
        assert!(protected_in(&home, Some(&home), &guarded).is_some());
        assert!(protected_in(&home.join(".config"), Some(&home), &guarded).is_some());
        assert!(protected_in(&home.join(".codex/rules"), Some(&home), &guarded).is_some());
        assert!(protected_in(&home.join("src/app"), Some(&home), &guarded).is_none());
        assert!(
            protected_in(&dir, Some(&home), &guarded).is_some(),
            "an ancestor of home's dirs"
        );
    }

    #[test]
    fn thread_answers_must_match_what_was_sent() {
        let mut a = agent();
        a.codex().sent = Some(("on-request", "read-only"));
        let good = json!({"approvalPolicy": "on-request", "approvalsReviewer": "user",
                          "sandbox": {"type": "readOnly"}});
        assert!(a.codex_thread_mismatch(&good).is_none());
        for (key, value) in [
            ("approvalPolicy", json!("never")),
            ("approvalPolicy", json!({"granular": {}})),
            ("approvalsReviewer", json!("auto_review")),
            ("sandbox", json!({"type": "workspaceWrite"})),
            ("sandbox", json!({"type": "dangerFullAccess"})),
            ("sandbox", json!(null)),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert!(a.codex_thread_mismatch(&bad).is_some(), "{bad}");
        }
    }

    #[test]
    fn a_rejected_turn_keeps_a_running_turn_busy() {
        let mut a = agent();
        a.busy = true;
        let codex = a.codex();
        codex.ready = true;
        codex.turn_active = true;
        codex.turn_id = Some("turn_1".into());
        codex.calls.insert("perch-9".into(), Call::Turn);
        let events = a.ingest(json!({"id": "perch-9", "error": {"message": "turn in progress"}}));
        assert_eq!(events[0]["kind"], "notice");
        assert!(a.busy, "only turn/completed ends the turn");
        // A prompt while a turn runs waits for it instead of going out.
        a.codex_prompt("next").unwrap();
        assert_eq!(a.codex().queued.len(), 1);
    }

    #[test]
    fn an_interrupt_before_the_turn_id_is_kept() {
        let mut a = agent();
        a.session_id = Some("thread_1".into());
        let codex = a.codex();
        codex.ready = true;
        codex.turn_active = true;
        a.interrupt().unwrap();
        assert!(a.codex().interrupt_wanted);
        // No process here, so sending fails, but it is tried once the id comes.
        let events = a.ingest(json!({
            "method": "turn/started",
            "params": {"threadId": "thread_1", "turn": {"id": "turn_1"}},
        }));
        assert!(
            events[0]["text"].as_str().unwrap().contains("interrupt"),
            "{events:?}"
        );
        assert!(!a.codex().interrupt_wanted);
    }
}

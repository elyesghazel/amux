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
    AgentPane, AgentSpec, MAX_INPUT_JSON, MAX_TEXT, clip, clip_json, result_text, str_at,
    valid_session_id, validate_model,
};

/// Permission modes of a Codex pane: `default` (approval `on-request`, sandbox
/// `workspace-write`), `untrusted` (asks before anything but known-safe reads)
/// and `read-only` (approval `on-request`, read-only sandbox).
pub const CODEX_MODES: &[&str] = &["default", "untrusted", "read-only"];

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
    "thread/tokenUsage/updated",
];

/// What one of perch's own requests to the app-server was for.
enum Call {
    Initialize,
    Thread { resume: bool },
    Turn,
    Interrupt,
}

/// The state of one app-server process.
#[derive(Default)]
pub(super) struct Codex {
    next_id: u64,
    calls: HashMap<String, Call>,
    /// The thread exists: prompts go out as `turn/start` at once.
    ready: bool,
    queued: VecDeque<String>,
    turn_id: Option<String>,
    /// Open approval requests: perch's `request_id` to the JSON-RPC id.
    requests: HashMap<String, Value>,
    /// The changes of file-change items, by item id, for their approvals.
    changes: HashMap<String, Value>,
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
    validate_model(spec.model.as_deref())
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

/// A JSON-RPC id as perch's `request_id`: a string as it is, a number in decimal.
fn request_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) if !s.is_empty() && s.len() <= 200 => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn notice(level: &str, text: &str) -> Value {
    json!({"kind": "notice", "level": level, "text": clip(text, MAX_TEXT)})
}

impl AgentPane {
    /// A Codex agent whose thread is open (prompts go out at once).
    #[cfg(test)]
    pub fn codex_ready(&self) -> bool {
        self.codex.as_ref().is_some_and(|c| c.ready)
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
        self.send(&json!({"id": id, "method": method, "params": params}))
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

    /// The settings every thread starts or resumes with.
    fn codex_thread_params(&self) -> Value {
        let (approval, sandbox) = policy(&self.spec.permission_mode);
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
        match self.session_id.clone().filter(|s| valid_session_id(s)) {
            Some(thread) => {
                params["threadId"] = thread.into();
                params["excludeTurns"] = true.into();
                self.codex_call(Call::Thread { resume: true }, "thread/resume", params)
            }
            None => self.codex_call(Call::Thread { resume: false }, "thread/start", params),
        }
    }

    fn codex_turn(&mut self, text: &str) -> Result<(), String> {
        let thread = self
            .session_id
            .clone()
            .ok_or("the Codex thread is not open")?;
        self.codex_call(
            Call::Turn,
            "turn/start",
            json!({
                "threadId": thread,
                "input": [{"type": "text", "text": text, "text_elements": []}],
            }),
        )
    }

    pub(super) fn codex_prompt(&mut self, text: &str) -> Result<(), String> {
        if self.codex().ready {
            return self.codex_turn(text);
        }
        let codex = self.codex();
        if codex.queued.len() >= MAX_QUEUED {
            return Err("Codex is still starting; try again in a moment".into());
        }
        codex.queued.push_back(text.to_owned());
        Ok(())
    }

    pub(super) fn codex_interrupt(&mut self) -> Result<(), String> {
        let codex = self.codex();
        codex.queued.clear();
        let Some(turn) = codex.turn_id.clone() else {
            return Ok(());
        };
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

    /// Turn one message from the app-server into events.
    pub(super) fn codex_ingest(&mut self, message: Value) -> Vec<Value> {
        let method = str_at(&message, "method").map(str::to_owned);
        match (method, message.get("id").cloned()) {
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
                    out.push(notice("error", &e));
                }
            }
            (Call::Initialize, Some(e)) => {
                out.push(notice("error", &format!("Codex refused to start: {e}")));
            }
            (Call::Thread { .. }, None) => {
                let thread = &result["thread"];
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
                self.codex().ready = true;
                while let Some(text) = self.codex().queued.pop_front() {
                    if let Err(e) = self.codex_turn(&text) {
                        out.push(notice("error", &e));
                    }
                }
            }
            (Call::Thread { resume: true }, Some(e)) => {
                let old = self.session_id.take().unwrap_or_default();
                out.push(notice(
                    "warn",
                    &format!("Codex could not resume thread {old} ({e}); starting a new thread."),
                ));
                if let Err(e) = self.codex_open_thread() {
                    out.push(notice("error", &e));
                }
            }
            (Call::Thread { resume: false }, Some(e)) => {
                self.busy = false;
                self.codex().queued.clear();
                out.push(notice(
                    "error",
                    &format!("Codex could not start a thread: {e}"),
                ));
            }
            (Call::Turn, None) => {
                if let Some(turn) = str_at(&result["turn"], "id") {
                    self.codex().turn_id = Some(clip(turn, 200));
                }
            }
            (Call::Turn, Some(e)) => {
                self.busy = false;
                out.push(json!({
                    "kind": "turn_end",
                    "subtype": "failed",
                    "is_error": true,
                    "text": e,
                    "duration_ms": null,
                    "cost_usd": null,
                }));
            }
            (Call::Interrupt, None) => {}
            (Call::Interrupt, Some(e)) => {
                out.push(notice("warn", &format!("Codex could not interrupt: {e}")));
            }
        }
        out
    }

    /// A request from the app-server: an approval, or something perch refuses.
    fn codex_request(&mut self, method: &str, id: Value, params: &Value) -> Vec<Value> {
        let Some(key) = request_key(&id) else {
            self.codex_refuse(id, method);
            return Vec::new();
        };
        let item = str_at(params, "itemId").map(|s| clip(s, 200));
        let reason = str_at(params, "reason").map(|s| clip(s, MAX_TEXT));
        let (tool_name, input, offers_session) = match method {
            "item/commandExecution/requestApproval" => {
                let mut input = json!({
                    "command": str_at(params, "command").unwrap_or(""),
                    "cwd": str_at(params, "cwd"),
                });
                if let Some(kind) = str_at(params, "kind").filter(|k| *k != "command") {
                    input["kind"] = kind.into();
                }
                if let Some(network) = params
                    .get("networkApprovalContext")
                    .filter(|v| !v.is_null())
                {
                    input["network"] = network.clone();
                }
                ("shell", input, true)
            }
            "item/fileChange/requestApproval" => {
                let changes = item
                    .as_deref()
                    .and_then(|item| self.codex().changes.get(item).cloned());
                let Some(changes) = changes else {
                    // Approving changes nobody has seen would be blind.
                    let _ = self.send(&json!({"id": id, "result": {"decision": "decline"}}));
                    return vec![notice(
                        "warn",
                        "Declined a Codex file change: perch did not receive the changes to show for review.",
                    )];
                };
                let mut input = json!({"changes": changes});
                let grant_root = str_at(params, "grantRoot");
                if let Some(root) = grant_root {
                    input["grant_root"] = root.into();
                }
                // Write access under a root for the rest of the session is
                // more than these changes: allow them once, never for the session.
                ("apply_patch", input, grant_root.is_none())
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
        let suggestions: Vec<Value> = if offers_session {
            vec![json!({"type": "acceptForSession", "destination": "session"})]
        } else {
            Vec::new()
        };
        let request = json!({
            "tool_name": tool_name,
            "tool_use_id": item,
            "description": reason,
            "input": input,
            "permission_suggestions": suggestions,
        });
        let events = self.permission(key.clone(), &request);
        if !self.pending.iter().any(|p| p.meta.request_id == key) {
            // Denied at once (too many open, input too long): already answered.
            self.codex().requests.remove(&key);
        }
        events
    }

    fn codex_notification(&mut self, method: &str, params: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        match method {
            "turn/started" => {
                self.busy = true;
                if let Some(turn) = str_at(&params["turn"], "id") {
                    self.codex().turn_id = Some(clip(turn, 200));
                }
            }
            "turn/completed" => {
                self.busy = false;
                let codex = self.codex();
                codex.turn_id = None;
                codex.changes.clear();
                let turn = &params["turn"];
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
                if let Some(info) = error.get("codexErrorInfo").filter(|v| !v.is_null()) {
                    event["error_info"] = clip_json(info, 1024);
                }
                out.push(event);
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
                if let Some(key) = params.get("requestId").and_then(request_key)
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
            "thread/compacted" => out.push(notice("info", "Codex compacted the conversation.")),
            _ => {}
        }
        out
    }

    fn codex_keep_changes(&mut self, item: &str, changes: Value) {
        let codex = self.codex();
        if codex.changes.len() >= MAX_ITEMS && !codex.changes.contains_key(item) {
            return;
        }
        codex.changes.insert(clip(item, 200), changes);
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
            ("contextCompaction", true) => {
                vec![notice("info", "Codex compacted the conversation.")]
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
            permission_mode: "default".into(),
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
    fn approvals_become_permission_requests_answered_with_codex_values() {
        let mut a = agent();
        let events = a.ingest(json!({
            "id": 7, "method": "item/commandExecution/requestApproval",
            "params": {"kind": "command", "threadId": "t", "turnId": "u", "itemId": "call_1",
                       "startedAtMs": 1, "environmentId": null, "command": "ls -la", "cwd": "/w",
                       "reason": "list files"},
        }));
        assert_eq!(events[0]["kind"], "permission");
        assert_eq!(events[0]["request_id"], "7");
        assert_eq!(events[0]["tool_name"], "shell");
        assert_eq!(events[0]["input"]["command"], "ls -la");
        assert_eq!(events[0]["description"], "list files");
        assert_eq!(events[0]["suggestions"][0]["type"], "acceptForSession");
        // Only an open request id of this agent, and the item it belongs to.
        assert!(
            a.answer("8", None, AgentDecision::Allow, None, None, true)
                .is_err()
        );
        assert!(
            a.answer("7", Some("other"), AgentDecision::Allow, None, None, true)
                .is_err()
        );
        assert_eq!(a.codex.as_ref().unwrap().requests["7"], json!(7));
        // Requests perch doesn't handle are refused, not held.
        let refused =
            a.ingest(json!({"id": 9, "method": "item/permissions/requestApproval", "params": {}}));
        assert_eq!(refused[0]["kind"], "notice");
        assert_eq!(a.pending.len(), 1);
    }

    #[test]
    fn file_changes_are_shown_whole_and_never_approved_blind() {
        let mut a = agent();
        let change = json!([{"path": "/w/a.txt", "kind": {"type": "add"}, "diff": "+one\n+two\n"}]);
        let started = a.ingest(json!({"method": "item/started", "params": {
            "item": {"type": "fileChange", "id": "p1", "changes": change, "status": "inProgress"},
            "threadId": "t", "turnId": "u", "startedAtMs": 1}}));
        assert_eq!(started[0]["kind"], "tool_use");
        let events = a.ingest(
            json!({"id": "r1", "method": "item/fileChange/requestApproval",
            "params": {"threadId": "t", "turnId": "u", "itemId": "p1", "startedAtMs": 1,
                       "grantRoot": "/w"}}),
        );
        assert_eq!(events[0]["input"]["changes"], change);
        // A multi-line diff needs the full view, and a grant root offers no "for the session".
        assert_eq!(events[0]["needs_review"], true);
        assert_eq!(events[0]["suggestions"], json!([]));
        assert!(
            a.answer("r1", None, AgentDecision::Allow, None, None, false)
                .is_err()
        );
        // Changes perch never saw are declined at once.
        let blind = a.ingest(
            json!({"id": "r2", "method": "item/fileChange/requestApproval",
            "params": {"threadId": "t", "turnId": "u", "itemId": "unknown", "startedAtMs": 1}}),
        );
        assert_eq!(blind[0]["kind"], "notice");
        assert_eq!(a.pending.len(), 1);
    }
}

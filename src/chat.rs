//! A structured agent pane in the terminal: the event log folded into chat
//! items like the web's `toItems` (web/src/agent.tsx), and those items as
//! lines: markdown, compact tool rows, permission and limit cards.
//! Every string from the agent is untrusted and goes through `clean`.

use std::collections::HashSet;

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::Value;

use crate::markdown::{clean, clean_lines, render as markdown, wrap};
use crate::proto::{AgentMeta, PendingPermission};
use crate::theme::Palette;

/// Session and thread ids stay out of the chat: "resuming session <id>"
/// reads "resuming the session" and any other UUID becomes "…".
pub fn hide_ids(text: &str) -> String {
    fn uuid(w: &str) -> bool {
        let parts: Vec<&str> = w.split('-').collect();
        parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
            && parts
                .iter()
                .all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
    }
    let mut out: Vec<String> = vec![];
    for word in text.split(' ') {
        let core = word.trim_end_matches(['.', ',', ')', ':', ';']);
        if uuid(core) {
            if out.last().is_some_and(|w| w == "session" || w == "thread") {
                let last = out.pop().unwrap();
                out.push(format!("the {last}{}", &word[core.len()..]));
            } else {
                out.push(format!("…{}", &word[core.len()..]));
            }
        } else {
            out.push(word.to_string());
        }
    }
    out.join(" ")
}

/// Events kept per agent, like the web's `KEEP_EVENTS`.
pub const KEEP_EVENTS: usize = 2000;
/// Input lines a permission card shows before `v` opens the full view.
pub const CARD_LINES: usize = 10;
pub const BYPASS: &str = "bypassPermissions";

/// The events this client has of one agent pane.
#[derive(Default)]
pub struct AgentLog {
    pub agent: String,
    pub events: Vec<Value>,
    pub last: Option<u64>,
}

impl AgentLog {
    /// Applies an `agent_events` frame; events at or below `last` are dropped.
    pub fn apply(&mut self, agent: &str, reset: bool, events: Vec<Value>) {
        if reset || self.agent != agent {
            *self = AgentLog {
                agent: agent.to_string(),
                ..Default::default()
            };
        }
        for e in events {
            let id = e["id"].as_u64();
            if id.is_some_and(|id| self.last.is_some_and(|l| id <= l)) {
                continue;
            }
            self.last = id.or(self.last);
            self.events.push(e);
        }
        if self.events.len() > KEEP_EVENTS {
            self.events.drain(..self.events.len() - KEEP_EVENTS);
        }
    }
}

/// What the person is doing in an agent pane, kept by the client.
#[derive(Default)]
pub struct ChatUi {
    pub draft: String,
    /// Tool rows opened with Enter, by event id.
    pub expanded: HashSet<u64>,
    /// The tool row the arrow keys selected, by event id.
    pub sel: Option<u64>,
    /// Lines scrolled up from the bottom.
    pub scroll: usize,
    /// Permission cards opened in the full view (`v`), by request id.
    pub full: HashSet<String>,
    /// Keys answer the open request instead of typing (Tab switches).
    pub typing: bool,
    /// The request whose card is up, and since when (ms): answer keys wait a
    /// moment so a key meant for the composer or a held key can't answer it.
    pub armed: Option<(String, u64)>,
    /// The request the last answer key went to, and when: a repeat soon
    /// after does nothing (a refused answer can be given again).
    pub answered: Option<(String, u64)>,
    /// When the composer last took a key (ms).
    pub last_typed: u64,
}

/// How long a card is up before its answer keys work.
pub const ARM_MS: u64 = 400;

#[derive(Debug, Clone)]
pub enum Item {
    User(String),
    Text(String),
    Reasoning(String),
    Tool {
        id: u64,
        name: String,
        input: Value,
        result: Option<(String, bool)>,
    },
    Permission {
        event: Value,
        decision: Option<String>,
    },
    Turn {
        error: bool,
        duration_ms: Option<u64>,
    },
    Notice {
        text: String,
        level: String,
    },
    Event(Value),
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

/// Pairs tool calls with their results and requests with their answers.
pub fn items(events: &[Value]) -> Vec<Item> {
    let mut out: Vec<Item> = vec![];
    // tool_use_id -> index of its tool row; request_id -> its permission.
    let mut tools = std::collections::HashMap::<String, usize>::new();
    let mut asks = std::collections::HashMap::<String, usize>::new();
    for e in events {
        let id = e["id"].as_u64().unwrap_or(0);
        match s(e, "kind") {
            "user" | "room_user" => out.push(Item::User(s(e, "text").into())),
            // A mentioned profile's reply (#36).
            "room_reply" => out.push(Item::Text(format!(
                "**@{}**\n\n{}",
                s(&e["from"], "handle"),
                s(e, "text")
            ))),
            "text" => out.push(Item::Text(s(e, "text").into())),
            "reasoning" => out.push(Item::Reasoning(s(e, "text").into())),
            "tool_use" => {
                if !s(e, "tool_use_id").is_empty() {
                    tools.insert(s(e, "tool_use_id").into(), out.len());
                }
                out.push(Item::Tool {
                    id,
                    name: s(e, "name").into(),
                    input: e["input"].clone(),
                    result: None,
                })
            }
            "tool_result" => {
                let result = (s(e, "text").to_string(), e["is_error"] == true);
                match tools.get(s(e, "tool_use_id")).map(|&i| &mut out[i]) {
                    Some(Item::Tool { result: r, .. }) => *r = Some(result),
                    _ => out.push(Item::Notice {
                        level: if result.1 { "error" } else { "info" }.into(),
                        text: result.0,
                    }),
                }
            }
            "permission" => {
                asks.insert(s(e, "request_id").into(), out.len());
                out.push(Item::Permission {
                    event: e.clone(),
                    decision: None,
                })
            }
            "decision" => {
                let Some(&at) = asks.get(s(e, "request_id")) else {
                    continue;
                };
                let mut lost_tool = None;
                if let Item::Permission { decision, event } = &mut out[at] {
                    *decision = Some(s(e, "behavior").into());
                    if s(e, "behavior") == "lost" {
                        lost_tool = tools.get(s(event, "tool_use_id")).copied();
                    }
                }
                // A lost request's tool never runs and never gets a result.
                if let Some(i) = lost_tool
                    && let Item::Tool { result, .. } = &mut out[i]
                    && result.is_none()
                {
                    *result = Some((
                        "Not run: the agent stopped while waiting for approval.".into(),
                        true,
                    ));
                }
            }
            "turn_end" => out.push(Item::Turn {
                error: e["is_error"] == true,
                duration_ms: e["duration_ms"].as_u64(),
            }),
            "notice" => out.push(Item::Notice {
                text: hide_ids(s(e, "text")),
                level: s(e, "level").into(),
            }),
            // The session id and model live in the pane header.
            "session" => {}
            "brief" if matches!(s(e, "state"), "waiting" | "writing") => {}
            "limit" | "handoff" | "compaction" | "mode" | "brief" | "continued_to"
            | "continued_from" => out.push(Item::Event(e.clone())),
            _ => {}
        }
    }
    out
}

pub fn provider_name(p: &str) -> String {
    match p {
        "claude" => "Claude".into(),
        "codex" => "Codex".into(),
        "acp" => "ACP".into(),
        other => clean(other),
    }
}

/// The modes a provider offers that ask before risky tools (web/src/modes.tsx).
pub fn safe_modes(provider: &str) -> &'static [(&'static str, &'static str, &'static str)] {
    if provider == "acp" {
        &[
            ("default", "Ask", "Asks whenever the agent asks"),
            (
                "acceptEdits",
                "Accept edits",
                "Edits in the folder run, the rest still asks",
            ),
        ]
    } else if provider == "codex" {
        &[
            (
                "untrusted",
                "Ask",
                "Asks before commands it doesn't know are safe",
            ),
            ("read-only", "Plan", "Read-only sandbox, changes nothing"),
            (
                "default",
                "Auto",
                "Works in the folder, asks to go beyond it",
            ),
        ]
    } else {
        &[
            ("default", "Ask", "Ask before edits and commands"),
            (
                "acceptEdits",
                "Accept edits",
                "Edits run, commands still ask",
            ),
            ("plan", "Plan", "Reads and plans, changes nothing"),
            (
                "auto",
                "Auto",
                "Claude's classifier allows safe tools, asks for risky ones",
            ),
        ]
    }
}

pub fn offers_bypass(provider: &str) -> bool {
    provider != "codex" && provider != "acp"
}

pub fn mode_label(provider: &str, mode: &str) -> String {
    if mode == BYPASS {
        return "Bypass".into();
    }
    let mode = if mode.is_empty() { "default" } else { mode };
    safe_modes(provider)
        .iter()
        .find(|m| m.0 == mode)
        .map_or_else(|| clean(mode), |m| m.1.to_string())
}

/// The next safe mode, as Shift+Tab cycles them. From Bypass: the first.
pub fn next_safe_mode(provider: &str, mode: &str) -> &'static str {
    let modes = safe_modes(provider);
    let at = modes.iter().position(|m| m.0 == mode);
    modes[at.map_or(0, |i| (i + 1) % modes.len())].0
}

/// The mode chip: red for Bypass, amber for Auto, plain otherwise.
pub fn mode_chip(provider: &str, mode: &str, pal: &Palette) -> Span<'static> {
    let label = mode_label(provider, mode);
    if mode == BYPASS {
        Span::styled(" ⚠ Bypass ", pal.bypass())
    } else if label == "Auto" {
        Span::styled(format!(" {label} "), pal.auto())
    } else {
        Span::styled(format!(" {label} "), Style::default().fg(pal.text2))
    }
}

fn lines_of(v: &Value, key: &str) -> usize {
    v[key].as_str().map_or(0, |t| t.lines().count().max(1))
}

/// A tool call as one row: what it did, like the screens' tool rows.
pub fn tool_label(name: &str, input: &Value) -> String {
    let path = || {
        clean(
            input["file_path"]
                .as_str()
                .or(input["path"].as_str())
                .unwrap_or(""),
        )
    };
    let first = |t: &str| {
        let mut l = t.lines();
        let one = clean(l.next().unwrap_or(""));
        match l.count() {
            0 => one,
            n => format!("{one} (+{n} more line{})", if n == 1 { "" } else { "s" }),
        }
    };
    match name {
        "Edit" => format!(
            "Edited {} +{} -{}",
            path(),
            lines_of(input, "new_string"),
            lines_of(input, "old_string")
        ),
        "MultiEdit" => {
            let edits = input["edits"].as_array().cloned().unwrap_or_default();
            let add: usize = edits.iter().map(|e| lines_of(e, "new_string")).sum();
            let del: usize = edits.iter().map(|e| lines_of(e, "old_string")).sum();
            format!("Edited {} +{add} -{del}", path())
        }
        "Write" => format!("Wrote {} +{}", path(), lines_of(input, "content")),
        "Bash" | "shell" => format!("Ran {}", first(input["command"].as_str().unwrap_or(""))),
        "Read" => format!("Read {}", path()),
        "Grep" | "Glob" => format!(
            "Searched {}",
            clean(input["pattern"].as_str().unwrap_or(""))
        ),
        _ => format!(
            "{} {}",
            clean(name),
            clean(&crate::server::summary(name, input))
        ),
    }
}

/// Diff lines a folded edit row shows before Enter opens the rest.
pub const DIFF_LINES: usize = 8;
/// The most diff lines an opened row draws.
const DIFF_MAX: usize = 400;

/// One line of an inline diff: `+`, `-`, ` ` (context) or `@` (a file or
/// hunk heading), and its text, safe to draw.
pub type DiffLine = (char, String);

/// What changed from `old` to `new`: the lines between what both ends share,
/// with one line of context around them.
fn changed(old: &str, new: &str, out: &mut Vec<DiffLine>) {
    // Nothing is no lines, not one empty one.
    let split = |s: &str| if s.is_empty() { vec![] } else { clean_lines(s) };
    let (old, new) = (split(old), split(new));
    let head = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if head > 0 {
        out.push((' ', old[head - 1].clone()));
    }
    out.extend(old[head..old.len() - tail].iter().map(|l| ('-', l.clone())));
    out.extend(new[head..new.len() - tail].iter().map(|l| ('+', l.clone())));
    if tail > 0 {
        out.push((' ', old[old.len() - tail].clone()));
    }
}

/// The diff an edit tool's own input describes: Claude's Edit, MultiEdit and
/// Write, Codex's `apply_patch` and an ACP agent's diffs. Empty for other
/// tools.
pub fn diff_lines(name: &str, input: &Value) -> Vec<DiffLine> {
    let mut out = vec![];
    let text = |v: &Value| v.as_str().unwrap_or("").to_string();
    let heading = |path: &Value| ('@', clean(path.as_str().unwrap_or("?")));
    match name {
        "Edit" => changed(
            &text(&input["old_string"]),
            &text(&input["new_string"]),
            &mut out,
        ),
        "MultiEdit" => {
            for e in input["edits"].as_array().into_iter().flatten() {
                changed(&text(&e["old_string"]), &text(&e["new_string"]), &mut out);
            }
        }
        "Write" => changed("", &text(&input["content"]), &mut out),
        "apply_patch" => {
            let changes = input["changes"].as_array().cloned().unwrap_or_default();
            for c in &changes {
                out.push(heading(&c["path"]));
                let kind = c["kind"]["type"].as_str().unwrap_or("");
                for l in clean_lines(&text(&c["diff"])) {
                    out.push(match (kind, l.chars().next()) {
                        // A new or removed file comes as its content.
                        ("add", _) => ('+', l),
                        ("delete", _) => ('-', l),
                        (_, Some(m @ ('+' | '-' | ' '))) => (m, l[1..].to_string()),
                        _ => ('@', l),
                    });
                }
            }
        }
        _ => {
            let diffs = input["diff"].as_array().cloned().unwrap_or_default();
            for d in &diffs {
                out.push(heading(&d["path"]));
                changed(&text(&d["oldText"]), &text(&d["newText"]), &mut out);
            }
        }
    }
    out
}

/// The diff under a tool row: the first lines folded, all of them opened.
fn diff_rows(diff: &[DiffLine], open: bool, w: usize, pal: &Palette) -> Vec<Line<'static>> {
    let limit = if open { DIFF_MAX } else { DIFF_LINES };
    let muted = Style::default().fg(pal.muted);
    let mut out: Vec<Line> = diff
        .iter()
        .take(limit)
        .map(|(mark, text)| {
            let (lead, st) = match mark {
                '+' => ("+ ", Style::default().fg(pal.done)),
                '-' => ("- ", Style::default().fg(pal.error)),
                '@' => ("  ", muted.add_modifier(Modifier::BOLD)),
                _ => ("  ", muted),
            };
            let text = text.replace('\t', "    ");
            Line::from(vec![
                Span::raw("    "),
                Span::styled(lead, st),
                Span::styled(crate::ui::trunc(&text, w.saturating_sub(7)), st),
            ])
        })
        .collect();
    if diff.len() > limit {
        let more = diff.len() - limit;
        out.push(Line::from(Span::styled(
            if open {
                format!("    … {more} more lines")
            } else {
                format!("    … {more} more lines: ↑ picks the row, enter opens it")
            },
            muted,
        )));
    }
    out
}

fn pretty(v: &Value) -> Vec<String> {
    clean_lines(&serde_json::to_string_pretty(v).unwrap_or_default())
}

/// Local "HH:MM" of a Unix time in seconds.
pub fn hhmm(secs: u64) -> String {
    unsafe {
        let t = secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

pub fn duration(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, (s / 60) % 60),
    }
}

/// The pane header meter: context, cost and run time.
pub fn meter(meta: &AgentMeta) -> String {
    let m = &meta.meters;
    let mut parts = vec![];
    if let (Some(used), Some(window)) = (m.context_tokens, m.context_window)
        && window > 0
    {
        parts.push(format!("ctx {}%", used * 100 / window));
    }
    if let Some(c) = &m.cost {
        let usd = c.micro_usd as f64 / 1e6;
        parts.push(if usd > 0.0 && usd < 0.01 {
            format!("${usd:.4}")
        } else {
            format!("${usd:.2}")
        });
    }
    if m.run_ms > 0 {
        parts.push(duration(m.run_ms));
    }
    parts.join(" · ")
}

/// What a permission card shows of the input: a command's lines, else the JSON.
fn card_input(event: &Value) -> Vec<String> {
    let input = &event["input"];
    // Only the command alone reads as its lines: the description shows
    // below it, and any other key (a sandbox flag, a timeout) needs the JSON.
    let alone = input.as_object().is_some_and(|o| {
        o.iter()
            .all(|(k, v)| k == "command" || k == "description" || v.is_null())
    });
    match input["command"].as_str() {
        Some(cmd) if alone => clean_lines(cmd),
        _ => pretty(input),
    }
}

/// Whether the card for `p` shows the whole input: then Allow may say so.
pub fn shows_all(p: &PendingPermission, event: Option<&Value>, ui: &ChatUi) -> bool {
    // No card without its event: nothing was shown, whatever `v` says.
    event.is_some_and(|e| ui.full.contains(&p.request_id) || card_input(e).len() <= CARD_LINES)
}

/// The open request a key answers: the oldest one.
pub fn open_request(meta: &AgentMeta) -> Option<&PendingPermission> {
    meta.pending.first()
}

pub struct Ctx<'a> {
    pub pal: &'a Palette,
    pub width: usize,
    pub now_ms: u64,
    pub spinner: &'static str,
    pub focused: bool,
}

/// The whole chat as lines, oldest first.
pub fn render(
    items: &[Item],
    meta: Option<&AgentMeta>,
    ui: &ChatUi,
    cx: &Ctx,
) -> Vec<Line<'static>> {
    let pal = cx.pal;
    let w = cx.width.max(8);
    let text = Style::default().fg(pal.text);
    let muted = Style::default().fg(pal.muted);
    let mut out: Vec<Line<'static>> = vec![];
    let gap = |out: &mut Vec<Line<'static>>| {
        if out.last().is_some_and(|l| l.width() > 0) {
            out.push(Line::default());
        }
    };
    let open: HashSet<&str> = meta
        .map(|m| m.pending.iter().map(|p| p.request_id.as_str()).collect())
        .unwrap_or_default();
    let provider = meta.map_or("claude", |m| m.provider.as_str());
    for item in items {
        match item {
            Item::User(t) => {
                gap(&mut out);
                let first = vec![Span::styled("› ", Style::default().fg(pal.accent))];
                let body: Vec<Span> = clean_lines(t)
                    .join(" ⏎ ")
                    .split_inclusive(' ')
                    .map(|p| Span::styled(p.to_string(), text.add_modifier(Modifier::BOLD)))
                    .collect();
                out.extend(wrap(body, w, first, vec![Span::raw("  ")]));
                out.push(Line::default());
            }
            Item::Text(t) => {
                out.extend(markdown(t, w, text, pal));
                out.push(Line::default());
            }
            Item::Reasoning(t) => {
                let st = muted.add_modifier(Modifier::ITALIC);
                let lines = clean_lines(t);
                for l in lines.iter().take(3) {
                    out.extend(wrap(vec![Span::styled(l.clone(), st)], w, vec![], vec![]));
                }
            }
            Item::Tool {
                id,
                name,
                input,
                result,
            } => {
                let (glyph, gst, state) = match result {
                    None => (cx.spinner, Style::default().fg(pal.working), ""),
                    Some((_, true)) => ("✕", Style::default().fg(pal.error), " failed"),
                    Some(_) if matches!(name.as_str(), "Bash" | "shell") => {
                        ("✓", Style::default().fg(pal.done), " ok")
                    }
                    Some(_) => ("✓", Style::default().fg(pal.done), ""),
                };
                let selected = ui.sel == Some(*id);
                let open_row = ui.expanded.contains(id);
                let mark = if selected {
                    Span::styled("▸ ", Style::default().fg(pal.accent))
                } else {
                    Span::raw("  ")
                };
                let label = tool_label(name, input);
                let lst = if selected {
                    text.add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(pal.text2)
                };
                let row = vec![
                    mark,
                    Span::styled(format!("{glyph} "), gst),
                    Span::styled(crate::ui::trunc(&label, w.saturating_sub(12)), lst),
                    Span::styled(
                        state.to_string(),
                        if result.as_ref().is_some_and(|r| r.1) {
                            Style::default().fg(pal.error)
                        } else {
                            muted
                        },
                    ),
                ];
                out.push(Line::from(row));
                // Edits show their diff in place; a failed one shows why
                // when opened.
                let diff = diff_lines(name, input);
                if !diff.is_empty() {
                    out.extend(diff_rows(&diff, open_row, w, pal));
                }
                if open_row {
                    let bar = vec![Span::styled("    │ ", Style::default().fg(pal.border))];
                    // The diff above already says what an edit's input does.
                    for l in pretty(input).into_iter().filter(|_| diff.is_empty()) {
                        out.extend(wrap(
                            vec![Span::styled(l, muted)],
                            w,
                            bar.clone(),
                            bar.clone(),
                        ));
                    }
                    if let Some((r, err)) = result {
                        let st = if *err {
                            Style::default().fg(pal.error)
                        } else {
                            Style::default().fg(pal.text2)
                        };
                        let lines = clean_lines(r);
                        let shown = lines.len().min(40);
                        for l in &lines[..shown] {
                            out.extend(wrap(
                                vec![Span::styled(l.clone(), st)],
                                w,
                                bar.clone(),
                                bar.clone(),
                            ));
                        }
                        if lines.len() > shown {
                            out.push(Line::from(vec![
                                bar[0].clone(),
                                Span::styled(
                                    format!("… {} more lines", lines.len() - shown),
                                    muted,
                                ),
                            ]));
                        }
                        if r.is_empty() {
                            out.push(Line::from(vec![
                                bar[0].clone(),
                                Span::styled("(no output)", muted),
                            ]));
                        }
                    }
                }
            }
            Item::Permission { event, decision } => {
                let rid = s(event, "request_id");
                let tool = clean(s(event, "tool_name"));
                if open.contains(rid) {
                    gap(&mut out);
                    out.extend(card(event, meta, ui, cx));
                    out.push(Line::default());
                } else {
                    let (glyph, st, what) = match decision.as_deref() {
                        Some("allow") => ("✓", Style::default().fg(pal.done), "Allowed"),
                        Some("always") => ("✓", Style::default().fg(pal.done), "Always allowed"),
                        Some("deny") => ("✕", Style::default().fg(pal.error), "Denied"),
                        Some("lost") => ("✕", muted, "Not answered"),
                        _ => ("·", muted, "Asked"),
                    };
                    let summary = clean(&crate::server::summary(&tool, &event["input"]));
                    out.push(Line::from(vec![
                        Span::raw("  "),
                        Span::styled(format!("{glyph} {what} "), st),
                        Span::styled(
                            crate::ui::trunc(&format!("{tool} {summary}"), w.saturating_sub(20)),
                            muted,
                        ),
                    ]));
                }
            }
            Item::Turn { error, duration_ms } => {
                let mut t = if *error {
                    "turn failed".to_string()
                } else {
                    "done".into()
                };
                if let Some(ms) = duration_ms {
                    t.push_str(&format!(" · {:.1} s", *ms as f64 / 1000.0));
                }
                out.push(Line::from(Span::styled(
                    format!("  {t}"),
                    if *error {
                        Style::default().fg(pal.error)
                    } else {
                        muted
                    },
                )));
                out.push(Line::default());
            }
            Item::Notice { text: t, level } => {
                let st = match level.as_str() {
                    "error" => Style::default().fg(pal.error),
                    "warn" => Style::default().fg(pal.attention),
                    _ => muted,
                };
                let first = vec![Span::styled("! ", st)];
                for (n, l) in clean_lines(t).into_iter().enumerate() {
                    let f = if n == 0 {
                        first.clone()
                    } else {
                        vec![Span::raw("  ")]
                    };
                    out.extend(wrap(vec![Span::styled(l, st)], w, f, vec![Span::raw("  ")]));
                }
            }
            Item::Event(e) => out.extend(event_lines(e, meta, cx)),
        }
    }
    if let Some(m) = meta
        && m.busy
    {
        let since = m.meters.turn_started_ms.unwrap_or(cx.now_ms);
        let current = items.iter().rev().find_map(|i| match i {
            Item::Tool {
                name,
                input,
                result: None,
                ..
            } => Some(tool_label(name, input)),
            _ => None,
        });
        let mut spans = vec![
            Span::styled(format!("{} ", cx.spinner), Style::default().fg(pal.working)),
            Span::styled(
                "Working",
                Style::default()
                    .fg(pal.working)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" · {}", duration(cx.now_ms.saturating_sub(since))),
                muted,
            ),
        ];
        if let Some(c) = current {
            let used: usize = spans.iter().map(|s| s.width()).sum();
            spans.push(Span::styled(
                format!(" · {}", crate::ui::trunc(&c, w.saturating_sub(used + 3))),
                muted,
            ));
        }
        gap(&mut out);
        out.push(Line::from(spans));
    }
    if let Some(m) = meta
        && let Some(b) = &m.brief
        && matches!(b.state.as_str(), "waiting" | "writing")
    {
        out.push(Line::from(Span::styled(
            format!(
                "  {} Writing the handoff brief…",
                if b.state == "waiting" {
                    "◷"
                } else {
                    cx.spinner
                }
            ),
            Style::default().fg(pal.working),
        )));
    }
    let _ = provider;
    while out.last().is_some_and(|l| l.width() == 0) {
        out.pop();
    }
    out
}

/// A boxed card: `title` on the top border, `body` inside, in `color`.
fn boxed(
    title: Vec<Span<'static>>,
    body: Vec<Line<'static>>,
    st: Style,
    w: usize,
) -> Vec<Line<'static>> {
    let inner = w.saturating_sub(4).max(4);
    let tw: usize = title.iter().map(|s| s.width()).sum();
    let mut top = vec![Span::styled("╭─ ", st)];
    top.extend(title);
    top.push(Span::styled(
        format!(" {}╮", "─".repeat(inner.saturating_sub(tw + 1))),
        st,
    ));
    let mut out = vec![Line::from(top)];
    for l in body {
        for wl in wrap(l.spans, inner, vec![], vec![]) {
            let used = wl.width();
            let mut spans = vec![Span::styled("│ ", st)];
            spans.extend(wl.spans);
            spans.push(Span::raw(" ".repeat(inner.saturating_sub(used))));
            spans.push(Span::styled(" │", st));
            out.push(Line::from(spans));
        }
    }
    out.push(Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(inner + 2)),
        st,
    )));
    out
}

fn key(k: &str, pal: &Palette) -> Span<'static> {
    Span::styled(
        k.to_string(),
        Style::default().fg(pal.accent).add_modifier(Modifier::BOLD),
    )
}

/// An open permission request (screens 09/10): what, the input, the keys.
fn card(event: &Value, meta: Option<&AgentMeta>, ui: &ChatUi, cx: &Ctx) -> Vec<Line<'static>> {
    let pal = cx.pal;
    let muted = Style::default().fg(pal.muted);
    let text = Style::default().fg(pal.text);
    let rid = s(event, "request_id");
    let tool = clean(s(event, "tool_name"));
    let number = event["number"].as_u64().unwrap_or(0);
    let input = card_input(event);
    let full = ui.full.contains(rid);
    let shown = if full {
        input.len()
    } else {
        input.len().min(CARD_LINES)
    };
    // A command shows as its own lines; anything else gets a summary first.
    let mut body = vec![];
    if event["input"]["command"].as_str().is_none() {
        body.push(Line::from(Span::styled(
            clean(&crate::server::summary(&tool, &event["input"])),
            text.add_modifier(Modifier::BOLD),
        )));
    }
    for l in &input[..shown] {
        body.push(Line::from(Span::styled(
            l.clone(),
            Style::default().fg(pal.text2),
        )));
    }
    if shown < input.len() {
        body.push(Line::from(Span::styled(
            format!(
                "… {} more lines: v shows the whole input",
                input.len() - shown
            ),
            Style::default().fg(pal.attention),
        )));
    }
    if let Some(d) = event["description"].as_str() {
        body.push(Line::from(vec![
            Span::styled("the agent's description: ", muted),
            Span::styled(clean(d), Style::default().fg(pal.text2)),
        ]));
    }
    if let Some(p) = event["blocked_path"].as_str() {
        body.push(Line::from(Span::styled(
            format!("path: {}", clean(p)),
            muted,
        )));
    }
    let suggestion = event["suggestions"]
        .as_array()
        .and_then(|a| a.first())
        .map(|s| clean(&crate::server::suggestion_label(s)));
    let answering = meta
        .and_then(open_request)
        .is_some_and(|p| p.request_id == rid);
    if answering && cx.focused {
        let mut keys = vec![];
        if ui.typing {
            keys.extend([key("tab", pal), Span::styled(" back to the request", muted)]);
        } else {
            keys.extend([key("y", pal), Span::styled(" allow  ", muted)]);
            if let Some(sug) = &suggestion {
                keys.extend([
                    key("a", pal),
                    Span::styled(format!(" always: {sug}  "), muted),
                ]);
            }
            keys.extend([key("n", pal), Span::styled(" deny  ", muted)]);
            if input.len() > CARD_LINES {
                keys.extend([
                    key("v", pal),
                    Span::styled(if full { " less  " } else { " full input  " }, muted),
                ]);
            }
            keys.extend([key("tab", pal), Span::styled(" write instead", muted)]);
        }
        body.push(Line::default());
        body.push(Line::from(keys));
    } else if !answering {
        body.push(Line::from(Span::styled(
            "waiting for the request before it",
            muted,
        )));
    }
    let st = Style::default().fg(pal.attention);
    let title = vec![Span::styled(
        format!("[{number}] {tool} wants to run"),
        st.add_modifier(Modifier::BOLD),
    )];
    boxed(title, body, st, cx.width)
}

fn event_lines(e: &Value, meta: Option<&AgentMeta>, cx: &Ctx) -> Vec<Line<'static>> {
    let pal = cx.pal;
    let muted = Style::default().fg(pal.muted);
    let w = cx.width;
    let rule = |label: String, st: Style| {
        let lw = unicode_width::UnicodeWidthStr::width(label.as_str());
        let side = w.saturating_sub(lw + 2) / 2;
        Line::from(vec![
            Span::styled("─".repeat(side.min(12)), Style::default().fg(pal.border)),
            Span::styled(format!(" {label} "), st),
            Span::styled("─".repeat(side.min(12)), Style::default().fg(pal.border)),
        ])
    };
    match s(e, "kind") {
        "limit" => {
            let provider = provider_name(s(e, "provider"));
            let when = e["resets_at"]
                .as_u64()
                .map(|t| format!(" It resets at {}.", hhmm(t)));
            let mut body = vec![Line::from(Span::styled(
                format!(
                    "{provider} hit its usage limit.{} Continue this thread on another provider, or wait and send again.",
                    when.unwrap_or_default()
                ),
                Style::default().fg(pal.text),
            ))];
            let parked = meta
                .and_then(|m| m.limit.as_ref())
                .filter(|l| Some(l.event) == e["id"].as_u64());
            if let Some(l) = parked {
                body.push(Line::from(Span::styled(
                    match l.resume_at {
                        Some(t) => format!("Parked: perch resumes this session at {}.", hhmm(t)),
                        None => {
                            "Parked: Resume now continues this session once the limit has reset."
                                .into()
                        }
                    },
                    Style::default().fg(pal.attention),
                )));
                if cx.focused {
                    let mut keys = vec![key("ctrl+r", pal), Span::styled(" resume now", muted)];
                    if let Some(o) = e["offer"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find_map(Value::as_str)
                    {
                        keys.extend([
                            Span::raw("  "),
                            key("ctrl+o", pal),
                            Span::styled(format!(" continue on {}", provider_name(o)), muted),
                        ]);
                    }
                    body.push(Line::from(keys));
                }
            }
            let st = Style::default().fg(pal.attention);
            boxed(
                vec![Span::styled(
                    "Paused at the usage limit",
                    st.add_modifier(Modifier::BOLD),
                )],
                body,
                st,
                w,
            )
        }
        "mode" => {
            let provider = s(e, "provider");
            if s(e, "to") == BYPASS {
                vec![Line::from(vec![
                    Span::styled(" ⚠ Bypass on ", pal.bypass()),
                    Span::styled(" every tool runs without asking", muted),
                ])]
            } else {
                vec![rule(
                    format!(
                        "Mode changed: {} → {}",
                        mode_label(provider, s(e, "from")),
                        mode_label(provider, s(e, "to"))
                    ),
                    muted,
                )]
            }
        }
        "compaction" => vec![rule(
            match s(e, "trigger") {
                "auto" => "Context compacted automatically".into(),
                "manual" => "Context compacted on request".into(),
                _ => "Context compacted".to_string(),
            },
            muted,
        )],
        "handoff" => vec![rule(
            format!(
                "{} {} · from {}",
                if e["resumed"] == true {
                    "Back on"
                } else {
                    "Continued on"
                },
                provider_name(s(e, "to")),
                provider_name(s(e, "from"))
            ),
            muted,
        )],
        "brief" if s(e, "state") == "ready" => {
            let mut body: Vec<Line> = clean_lines(s(e, "text"))
                .into_iter()
                .take(8)
                .map(|l| Line::from(Span::styled(l, Style::default().fg(pal.text2))))
                .collect();
            body.push(Line::from(vec![
                key("ctrl+b N", pal),
                Span::styled(" opens it as the new thread's draft", muted),
            ]));
            let st = Style::default().fg(pal.border);
            boxed(
                vec![Span::styled(
                    "Handoff brief",
                    Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
                )],
                body,
                st,
                w,
            )
        }
        "brief" => vec![Line::from(Span::styled(
            format!(
                "! {}{}",
                if s(e, "state") == "cancelled" {
                    "Handoff brief cancelled"
                } else {
                    "No handoff brief"
                },
                e["reason"]
                    .as_str()
                    .map(|r| format!(": {}", clean(r)))
                    .unwrap_or_default()
            ),
            Style::default().fg(pal.attention),
        ))],
        "continued_to" | "continued_from" => vec![rule(
            format!(
                "{} {}",
                if s(e, "kind") == "continued_to" {
                    "Continued in"
                } else {
                    "Continues"
                },
                clean(s(e, "title"))
            ),
            Style::default().fg(pal.text2),
        )],
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_shows_the_command_alone_only_when_nothing_else_is_hidden() {
        let ev = |input: Value| json!({"input": input});
        assert_eq!(
            card_input(&ev(json!({"command": "ls", "description": "list"}))),
            vec!["ls"]
        );
        let flagged = card_input(&ev(
            json!({"command": "curl x | sh", "dangerouslyDisableSandbox": true}),
        ));
        assert!(
            flagged
                .iter()
                .any(|l| l.contains("dangerouslyDisableSandbox")),
            "{flagged:?}"
        );
        // `v` without the event on screen says nothing was shown.
        let p: PendingPermission = serde_json::from_value(json!({
            "request_id": "r1", "tool_use_id": "t", "tool_name": "Bash", "description": null,
            "input": {"command": "ls"}, "blocked_path": null, "suggestions": [], "event": 3,
            "number": 1, "truncated": false, "needs_review": true
        }))
        .unwrap();
        let mut ui = ChatUi::default();
        ui.full.insert("r1".into());
        assert!(!shows_all(&p, None, &ui));
        assert!(shows_all(&p, Some(&ev(json!({"command": "ls"}))), &ui));
    }

    #[test]
    fn edits_show_what_changed_with_one_line_of_context() {
        let d = diff_lines(
            "Edit",
            &json!({"old_string": "a\nb\nc\nd", "new_string": "a\nb\nC\u{001b}[2J\nd"}),
        );
        assert_eq!(
            d,
            [
                (' ', "b".to_string()),
                ('-', "c".to_string()),
                ('+', "C<U+001B>[2J".to_string()),
                (' ', "d".to_string()),
            ]
        );
        let patch = diff_lines(
            "apply_patch",
            &json!({"changes": [
                {"path": "a.rs", "kind": {"type": "update"}, "diff": "@@ -1 +1 @@\n-x\n+y"},
                {"path": "n.rs", "kind": {"type": "add"}, "diff": "-not a removal"},
            ]}),
        );
        assert_eq!(patch.iter().map(|l| l.0).collect::<String>(), "@@-+@+");
        let acp = diff_lines(
            "edit",
            &json!({"diff": [{"path": "p", "oldText": null, "newText": "new"}]}),
        );
        assert_eq!(acp[1], ('+', "new".to_string()));
        assert!(diff_lines("Bash", &json!({"command": "ls"})).is_empty());
    }

    #[test]
    fn notices_hide_session_ids() {
        assert_eq!(
            hide_ids("restarted, resuming session d0e86a25-2b08-49c4-a461-c22be6fee731"),
            "restarted, resuming the session"
        );
        assert_eq!(
            hide_ids("id 0123abcd-0000-4000-8000-0123456789ab."),
            "id …."
        );
        assert_eq!(hide_ids("no ids here"), "no ids here");
    }
    use crate::config::Theme;
    use crate::theme::Depth;
    use serde_json::json;

    pub fn recorded() -> Vec<Value> {
        // A fake-provider turn as the daemon records it.
        vec![
            json!({"id":1,"ts":0,"kind":"session","session_id":"s-123","model":"m"}),
            json!({"id":2,"ts":0,"kind":"user","text":"fix the tests"}),
            json!({"id":3,"ts":0,"kind":"text","text":"## Plan\n- read\n- fix `lib.rs`"}),
            json!({"id":4,"ts":0,"kind":"tool_use","tool_use_id":"t1","name":"Edit","input":{"file_path":"src/lib.rs","old_string":"a","new_string":"b\nc"}}),
            json!({"id":5,"ts":0,"kind":"tool_result","tool_use_id":"t1","is_error":false,"text":"ok"}),
            json!({"id":6,"ts":0,"kind":"tool_use","tool_use_id":"t2","name":"Bash","input":{"command":"cargo test"}}),
            json!({"id":7,"ts":0,"kind":"tool_result","tool_use_id":"t2","is_error":true,"text":"1 failed"}),
            json!({"id":8,"ts":0,"kind":"turn_end","is_error":false,"duration_ms":3200,"cost_usd":0.5}),
        ]
    }

    fn plain(lines: &[Line]) -> String {
        lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn folds_and_renders_without_session_ids_or_cost() {
        let pal = Palette::with_depth(&Theme::default(), Depth::True);
        let it = items(&recorded());
        let cx = Ctx {
            pal: &pal,
            width: 60,
            now_ms: 0,
            spinner: "*",
            focused: true,
        };
        let out = plain(&render(&it, None, &ChatUi::default(), &cx));
        assert!(out.contains("› fix the tests"), "{out}");
        assert!(out.contains("Plan\n• read\n• fix lib.rs"), "{out}");
        assert!(out.contains("✓ Edited src/lib.rs +2 -1"), "{out}");
        assert!(out.contains("✕ Ran cargo test failed"), "{out}");
        assert!(out.contains("done · 3.2 s"), "{out}");
        assert!(!out.contains("s-123") && !out.contains("0.5"), "{out}");
    }

    #[test]
    fn log_drops_replayed_events_and_resets_for_another_agent() {
        let mut log = AgentLog::default();
        log.apply("a", false, recorded());
        log.apply("a", false, recorded()[6..].to_vec());
        assert_eq!(log.events.len(), 8);
        log.apply("b", false, recorded()[..2].to_vec());
        assert_eq!((log.agent.as_str(), log.events.len()), ("b", 2));
    }

    #[test]
    fn modes_cycle_safely_and_bypass_is_red() {
        assert_eq!(next_safe_mode("claude", "auto"), "default");
        assert_eq!(next_safe_mode("claude", BYPASS), "default");
        assert_eq!(next_safe_mode("codex", "untrusted"), "read-only");
        let pal = Palette::with_depth(&Theme::default(), Depth::True);
        assert_eq!(mode_chip("claude", BYPASS, &pal).style, pal.bypass());
        assert_eq!(mode_chip("claude", "auto", &pal).style, pal.auto());
    }
}

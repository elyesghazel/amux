//! The TUI side of structured agent panes (#58): event subscriptions, the
//! composer, answering requests, the mode picker with its Bypass confirm,
//! the home prompt and continuing a thread. The daemon checks every command
//! (scope, in-pane refusals, `confirm_bypass`); nothing here relaxes them.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

use super::{App, Overlay};
use crate::chat::{self, BYPASS};
use crate::layout::PaneId;
use crate::proto::{AgentCursor, AgentDecision, ClientMsg, Command, PaneMeta};

/// Who a mode pick is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeTarget {
    Pane(PaneId),
    Home,
}

/// The home prompt (screen 01): a task, its folder, provider and mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeDraft {
    pub prompt: String,
    pub folder: String,
    pub provider: String,
    pub mode: String,
    /// Bypass was confirmed in this draft's confirm dialog.
    pub bypass_confirmed: bool,
    /// 0 prompt, 1 folder, 2 provider, 3 mode.
    pub field: usize,
    pub model: Option<String>,
    /// Continue this pane's thread with its brief (#57).
    pub continue_from: Option<PaneId>,
    /// The continued thread's mode when it was not taken over (Auto, Bypass).
    pub was: Option<String>,
}

impl HomeDraft {
    /// Bypass was confirmed for the folder it showed: another folder asks
    /// again (web: a picked mode resets with the folder).
    pub fn folder_changed(&mut self) {
        if self.mode == BYPASS || self.bypass_confirmed {
            self.mode = safe_default(&self.provider).into();
            self.bypass_confirmed = false;
        }
    }
}

impl Default for HomeDraft {
    fn default() -> Self {
        HomeDraft {
            prompt: String::new(),
            folder: std::env::current_dir()
                .map(|d| d.display().to_string())
                .unwrap_or_default(),
            provider: "claude".into(),
            mode: "default".into(),
            bypass_confirmed: false,
            field: 0,
            model: None,
            was: None,
            continue_from: None,
        }
    }
}

pub const PROVIDERS: [&str; 2] = ["claude", "codex"];

/// An agent pane's state the way the web's `activity()` sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Activity {
    Needs,
    Parked,
    Working,
    Done,
    Idle,
    Exited,
}

pub fn activity(p: &PaneMeta) -> Activity {
    use crate::proto::{AgentState, RingKind};
    if let Some(a) = &p.agent
        && a.limit.is_some()
        && !a.busy
        && a.pending.is_empty()
    {
        return Activity::Parked;
    }
    if p.ring
        .as_ref()
        .is_some_and(|r| r.kind == RingKind::Attention)
        || p.state == AgentState::NeedsInput
        || p.agent.as_ref().is_some_and(|a| !a.pending.is_empty())
    {
        return Activity::Needs;
    }
    if p.exited.is_some() || p.state == AgentState::Exited {
        return Activity::Exited;
    }
    if p.working || p.state == AgentState::Working {
        return Activity::Working;
    }
    if p.ring.as_ref().is_some_and(|r| r.kind == RingKind::Done) || p.state == AgentState::Done {
        return Activity::Done;
    }
    Activity::Idle
}

fn plain_char(k: &KeyEvent) -> Option<char> {
    match k.code {
        KeyCode::Char(c)
            if !k.modifiers.contains(KeyModifiers::CONTROL)
                && !k.modifiers.contains(KeyModifiers::ALT) =>
        {
            Some(c)
        }
        _ => None,
    }
}

/// Auto and Bypass run tools without asking: a continued thread starts in Ask.
pub fn carried_mode(provider: &str, mode: &str) -> (String, Option<String>) {
    let elevated = mode == BYPASS
        || if provider == "codex" {
            mode == "default"
        } else {
            mode == "auto"
        };
    if elevated {
        (safe_default(provider).into(), Some(mode.into()))
    } else {
        (mode.into(), None)
    }
}

/// A provider's Ask mode.
pub fn safe_default(provider: &str) -> &'static str {
    chat::safe_modes(provider)
        .first()
        .map_or("default", |m| m.0)
}

fn newline(k: &KeyEvent) -> bool {
    k.code == KeyCode::Enter
        && (k.modifiers.contains(KeyModifiers::SHIFT) || k.modifiers.contains(KeyModifiers::ALT))
}

impl App {
    pub fn agent_meta(&self, id: PaneId) -> Option<&crate::proto::AgentMeta> {
        self.views.get(&id)?.meta.agent.as_ref()
    }

    /// Ask for the events of agent panes this client doesn't follow yet (or
    /// all of them again after a reconnect), from what it already has.
    pub(super) fn subscribe_agents(&mut self, all: bool) {
        if all {
            self.agent_refused.clear();
        }
        let mut cursors = vec![];
        for (id, p) in &self.views {
            let Some(a) = &p.meta.agent else { continue };
            if !all && (self.agent_subs.contains(id) || self.agent_refused.contains(id)) {
                continue;
            }
            let log = self.logs.get(id).filter(|l| l.agent == a.id);
            cursors.push(AgentCursor {
                id: *id,
                agent: log.map(|l| l.agent.clone()),
                after: log.and_then(|l| l.last),
            });
        }
        self.logs.retain(|id, _| self.views.contains_key(id));
        self.chats.retain(|id, _| self.views.contains_key(id));
        self.agent_subs.retain(|id| self.views.contains_key(id));
        self.agent_refused.retain(|id| self.views.contains_key(id));
        if !cursors.is_empty() {
            cursors.sort_by_key(|c| c.id);
            self.agent_subs.extend(cursors.iter().map(|c| c.id));
            (self.send)(ClientMsg::AgentSubscribe { panes: cursors });
        }
    }

    pub(super) fn agent_events(
        &mut self,
        pane: PaneId,
        agent: &str,
        reset: bool,
        events: Vec<Box<serde_json::value::RawValue>>,
    ) {
        let events: Vec<Value> = events
            .iter()
            .filter_map(|e| serde_json::from_str(e.get()).ok())
            .collect();
        self.logs
            .entry(pane)
            .or_default()
            .apply(agent, reset, events);
    }

    /// The client's clock in ms (fixed in tests).
    pub(super) fn clock_ms(&self) -> u64 {
        self.now_ms.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default()
        })
    }

    /// Note when each pane's open request got its card on screen. A request
    /// that comes in while the person is typing leaves the keys with the
    /// composer: Tab switches to the card.
    pub(super) fn arm_cards(&mut self) {
        let now = self.clock_ms();
        let panes: Vec<(PaneId, String, u64)> = self
            .views
            .values()
            .filter_map(|p| {
                let req = chat::open_request(p.meta.agent.as_ref()?)?;
                Some((p.meta.id, req.request_id.clone(), req.event))
            })
            .collect();
        for (pane, request_id, event) in panes {
            let shown = self
                .logs
                .get(&pane)
                .is_some_and(|l| l.events.iter().any(|e| e["id"].as_u64() == Some(event)));
            let ui = self.chats.entry(pane).or_default();
            if !shown || ui.armed.as_ref().is_some_and(|(id, _)| *id == request_id) {
                continue;
            }
            ui.armed = Some((request_id, now));
            if !ui.draft.is_empty() || now.saturating_sub(ui.last_typed) < 1000 {
                ui.typing = true;
            }
        }
    }

    fn agent_cmd(&mut self, command: Command) {
        self.command(command);
    }

    /// Keys in a focused agent pane: the composer, or the open request's card.
    pub(super) fn chat_key(&mut self, pane: PaneId, k: KeyEvent) {
        let Some(meta) = self.agent_meta(pane).cloned() else {
            return;
        };
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let now = self.clock_ms();
        let request = chat::open_request(&meta).cloned();
        let ui = self.chats.entry(pane).or_default();
        if request.is_none() {
            ui.typing = false;
        }
        // The open request's card has the keys until Tab switches to typing.
        if let Some(req) = &request
            && !ui.typing
        {
            let event = self
                .logs
                .get(&pane)
                .and_then(|l| {
                    l.events
                        .iter()
                        .find(|e| e["id"].as_u64() == Some(req.event))
                })
                .cloned();
            let ui = self.chats.entry(pane).or_default();
            // Answer keys work on the card that is up, once it has been up
            // for a moment, and once per request.
            let ready = event.is_some()
                && ui.armed.as_ref().is_some_and(|(id, since)| {
                    *id == req.request_id && now.saturating_sub(*since) >= chat::ARM_MS
                })
                && !ui.answered.as_ref().is_some_and(|(id, at)| {
                    *id == req.request_id && now.saturating_sub(*at) < 1500
                });
            if !ready && matches!(k.code, KeyCode::Char('y' | 'a' | 'n')) && !ctrl {
                return;
            }
            let decision = match k.code {
                KeyCode::Char('y') if !ctrl => Some(AgentDecision::Allow),
                KeyCode::Char('a') if !ctrl && !req.suggestions.is_empty() => {
                    Some(AgentDecision::Always)
                }
                KeyCode::Char('n') if !ctrl => Some(AgentDecision::Deny),
                KeyCode::Char('v') if !ctrl && event.is_some() => {
                    if !ui.full.remove(&req.request_id) {
                        ui.full.insert(req.request_id.clone());
                    }
                    None
                }
                KeyCode::Tab => {
                    ui.typing = true;
                    None
                }
                _ => {
                    if !self.chat_nav(pane, &k) {
                        self.flash("y allow · n deny · tab write instead", false);
                    }
                    return;
                }
            };
            let ui = self.chats.entry(pane).or_default();
            if let Some(decision) = decision {
                // Only a card that showed the whole input may say so; the
                // daemon refuses to allow a `needs_review` request without it.
                let full_view = chat::shows_all(req, event.as_ref(), ui);
                ui.answered = Some((req.request_id.clone(), now));
                self.agent_cmd(Command::AgentAnswer {
                    pane,
                    request_id: req.request_id.clone(),
                    tool_use_id: req.tool_use_id.clone(),
                    decision,
                    suggestion: (decision == AgentDecision::Always).then_some(0),
                    message: None,
                    full_view,
                });
            }
            return;
        }
        if self.composer_key(pane, &k) || self.chat_nav(pane, &k) {
            return;
        }
        let before = self
            .chats
            .get(&pane)
            .map(|c| c.draft.clone())
            .unwrap_or_default();
        let ui = self.chats.entry(pane).or_default();
        match k.code {
            KeyCode::Tab if request.is_some() => ui.typing = false,
            KeyCode::BackTab => {
                let next = chat::next_safe_mode(&meta.provider, &meta.permission_mode);
                self.agent_cmd(Command::AgentSetMode {
                    pane,
                    mode: next.into(),
                    confirm_bypass: false,
                });
            }
            _ if newline(&k) => ui.draft.push('\n'),
            KeyCode::Enter => {
                let text = ui.draft.trim().to_string();
                if !text.is_empty() {
                    ui.draft.clear();
                    ui.scroll = 0;
                    if !self.say_to_room(pane, &text) {
                        self.agent_cmd(Command::AgentPrompt { pane, text });
                    }
                }
            }
            KeyCode::Backspace => {
                ui.draft.pop();
            }
            KeyCode::Char('c') if ctrl => {
                if !ui.draft.is_empty() {
                    ui.draft.clear();
                } else if meta.busy {
                    self.agent_cmd(Command::AgentInterrupt { pane });
                }
            }
            KeyCode::Char('r') if ctrl && meta.limit.is_some() => {
                self.agent_cmd(Command::AgentResume { pane });
            }
            KeyCode::Char('o') if ctrl && meta.limit.is_some() => {
                let other = if meta.provider == "codex" {
                    "claude"
                } else {
                    "codex"
                };
                self.agent_cmd(Command::AgentHandoff {
                    pane,
                    provider: other.into(),
                });
            }
            _ => {
                if let Some(c) = plain_char(&k) {
                    ui.draft.push(c);
                    ui.last_typed = now;
                }
            }
        }
        self.composer_changed(pane, &before);
    }

    /// Scrolling and the tool rows. True when the key was one of those.
    fn chat_nav(&mut self, pane: PaneId, k: &KeyEvent) -> bool {
        let tools: Vec<u64> = self
            .logs
            .get(&pane)
            .map(|l| {
                l.events
                    .iter()
                    .filter(|e| e["kind"] == "tool_use")
                    .filter_map(|e| e["id"].as_u64())
                    .collect()
            })
            .unwrap_or_default();
        let ui = self.chats.entry(pane).or_default();
        let empty = ui.draft.is_empty();
        match k.code {
            KeyCode::PageUp => ui.scroll += 10,
            KeyCode::PageDown => ui.scroll = ui.scroll.saturating_sub(10),
            KeyCode::Up if empty && !tools.is_empty() => {
                let at = ui.sel.and_then(|s| tools.iter().position(|&t| t == s));
                ui.sel = Some(tools[at.map_or(tools.len() - 1, |i| i.saturating_sub(1))]);
            }
            KeyCode::Down if empty && ui.sel.is_some() => {
                let at = ui.sel.and_then(|s| tools.iter().position(|&t| t == s));
                ui.sel = at.and_then(|i| tools.get(i + 1)).copied();
            }
            KeyCode::Enter if empty && ui.sel.is_some() => {
                let id = ui.sel.unwrap();
                if !ui.expanded.remove(&id) {
                    ui.expanded.insert(id);
                }
            }
            KeyCode::Esc if ui.sel.is_some() || ui.scroll > 0 => {
                ui.sel = None;
                ui.scroll = 0;
            }
            _ => return false,
        }
        true
    }

    pub(super) fn chat_paste(&mut self, pane: PaneId, text: &str) {
        let ui = self.chats.entry(pane).or_default();
        let before = ui.draft.clone();
        ui.draft.push_str(&text.replace("\r\n", "\n"));
        self.composer_changed(pane, &before);
    }

    /// The mode picker for the focused agent pane (or the home draft).
    pub(super) fn open_mode_picker(&mut self) {
        let target = match self.focused() {
            Some(id) if self.agent_meta(id).is_some() && !self.home_open() => ModeTarget::Pane(id),
            _ if self.home_open() => ModeTarget::Home,
            _ => {
                self.flash("the mode picker is for agent panes", true);
                return;
            }
        };
        self.overlay = Overlay::Mode { target, sel: 0 };
    }

    pub fn mode_of(&self, target: ModeTarget) -> (String, String) {
        match target {
            ModeTarget::Pane(id) => self
                .agent_meta(id)
                .map(|a| (a.provider.clone(), a.permission_mode.clone()))
                .unwrap_or_else(|| ("claude".into(), "default".into())),
            ModeTarget::Home => (self.home.provider.clone(), self.home.mode.clone()),
        }
    }

    /// The picker's options: the safe modes, then Bypass where offered.
    pub fn mode_options(provider: &str) -> Vec<(&'static str, &'static str, &'static str)> {
        let mut out = chat::safe_modes(provider).to_vec();
        if chat::offers_bypass(provider) {
            out.push((BYPASS, "Bypass", "Runs every tool without asking"));
        }
        out
    }

    pub(super) fn mode_key(&mut self, k: KeyEvent, target: ModeTarget, sel: usize) -> Overlay {
        let (provider, _) = self.mode_of(target);
        let opts = Self::mode_options(&provider);
        let n = opts.len();
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => Overlay::Mode {
                target,
                sel: (sel + 1) % n,
            },
            KeyCode::Up | KeyCode::Char('k') => Overlay::Mode {
                target,
                sel: (sel + n - 1) % n,
            },
            KeyCode::Enter => {
                let mode = opts[sel.min(n - 1)].0;
                if mode == BYPASS {
                    // Turning Bypass on always asks first (screen 22).
                    return Overlay::Bypass { target };
                }
                self.set_mode(target, mode, false);
                Overlay::None
            }
            _ => Overlay::None,
        }
    }

    pub(super) fn bypass_key(&mut self, k: KeyEvent, target: ModeTarget) -> Overlay {
        if k.code == KeyCode::Char('B') {
            self.set_mode(target, BYPASS, true);
        }
        Overlay::None
    }

    fn set_mode(&mut self, target: ModeTarget, mode: &str, confirmed: bool) {
        match target {
            ModeTarget::Pane(pane) => self.agent_cmd(Command::AgentSetMode {
                pane,
                mode: mode.into(),
                confirm_bypass: confirmed && mode == BYPASS,
            }),
            ModeTarget::Home => {
                self.home.mode = mode.into();
                self.home.bypass_confirmed = confirmed && mode == BYPASS;
            }
        }
    }

    /// The home prompt shows when nothing is open, or on request.
    pub fn home_open(&self) -> bool {
        self.workspaces.is_empty() || self.home_shown
    }

    pub(super) fn home_key(&mut self, k: KeyEvent) {
        let h = &mut self.home;
        match k.code {
            KeyCode::Esc if !self.workspaces.is_empty() => self.home_shown = false,
            KeyCode::Tab => h.field = (h.field + 1) % 4,
            KeyCode::BackTab if h.field == 0 => {
                h.mode = chat::next_safe_mode(&h.provider, &h.mode).into();
                h.bypass_confirmed = false;
            }
            KeyCode::BackTab => h.field = (h.field + 3) % 4,
            _ if newline(&k) && h.field == 0 => h.prompt.push('\n'),
            // A brief is untrusted text to check: Enter is a new line and
            // ctrl+s starts it (web: Ctrl+Enter).
            KeyCode::Char('s') if k.modifiers.contains(KeyModifiers::CONTROL) => self.start_home(),
            KeyCode::Enter if h.field == 0 && h.continue_from.is_some() => h.prompt.push('\n'),
            KeyCode::Enter if h.field == 3 => self.open_mode_picker(),
            KeyCode::Enter if h.field != 2 => self.start_home(),
            KeyCode::Enter | KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                if h.field == 2 =>
            {
                let i = PROVIDERS.iter().position(|p| *p == h.provider).unwrap_or(0);
                h.provider = PROVIDERS[(i + 1) % PROVIDERS.len()].into();
                // Modes differ per provider; start from its Ask mode.
                h.mode = safe_default(&h.provider).into();
                h.bypass_confirmed = false;
                h.model = None;
            }
            KeyCode::Backspace if h.field == 0 => {
                h.prompt.pop();
            }
            KeyCode::Backspace if h.field == 1 => {
                h.folder.pop();
                h.folder_changed();
            }
            _ => match (plain_char(&k), h.field) {
                (Some(c), 0) => h.prompt.push(c),
                (Some(c), 1) => {
                    h.folder.push(c);
                    h.folder_changed();
                }
                _ => {}
            },
        }
    }

    pub(super) fn home_paste(&mut self, text: &str) {
        match self.home.field {
            0 => self.home.prompt.push_str(&text.replace("\r\n", "\n")),
            1 => {
                self.home.folder.push_str(&text.replace(['\n', '\r'], ""));
                self.home.folder_changed();
            }
            _ => {}
        }
    }

    /// Starts the home draft as a new agent: Bypass only with its confirm.
    fn start_home(&mut self) {
        let h = self.home.clone();
        let prompt = h.prompt.trim().to_string();
        if prompt.is_empty() {
            self.flash("describe the task first", true);
            return;
        }
        let folder = h.folder.trim();
        self.command(Command::NewAgent {
            provider: Some(h.provider.clone()),
            preset: None,
            cwd: (!folder.is_empty()).then(|| folder.into()),
            cwd_from: None,
            model: h.model.clone(),
            effort: None,
            prompt: Some(prompt),
            area: self.main_area.into(),
            permission_mode: Some(h.mode.clone()),
            confirm_bypass: h.mode == BYPASS && h.bypass_confirmed,
            continue_from: h.continue_from,
            chat: None,
        });
        self.home = HomeDraft {
            folder: h.folder,
            provider: h.provider,
            ..HomeDraft::default()
        };
        self.home_shown = false;
    }

    /// Continue the focused agent's thread (#57): ask for a brief, then open
    /// it as the home draft. Never sent without the person pressing Enter.
    pub(super) fn continue_thread(&mut self) {
        let Some(pane) = self.focused() else { return };
        let Some(meta) = self.agent_meta(pane).cloned() else {
            self.flash("continue in a new thread works on agent panes", true);
            return;
        };
        match &meta.brief {
            Some(b) if b.state == "ready" => {
                let folder = self
                    .views
                    .get(&pane)
                    .and_then(|p| p.meta.cwd.clone())
                    .map(|c| c.display().to_string())
                    .unwrap_or_default();
                // Auto and Bypass are never carried over (web: carriedMode):
                // the new thread starts in Ask and names the old mode.
                let (mode, was) = carried_mode(&meta.provider, &meta.permission_mode);
                self.home = HomeDraft {
                    prompt: b.text.clone().unwrap_or_default(),
                    folder,
                    provider: meta.provider.clone(),
                    mode,
                    bypass_confirmed: false,
                    field: 0,
                    model: meta.model.clone(),
                    continue_from: Some(pane),
                    was,
                };
                self.home_shown = true;
            }
            Some(_) => self.flash("the agent is writing its handoff brief", false),
            None => {
                self.agent_cmd(Command::AgentBrief { pane });
                self.flash("asking the agent for a handoff brief", false);
            }
        }
    }

    /// (working, need you, done) over every pane, like the web's status bar.
    pub fn tallies(&self) -> (usize, usize, usize) {
        let mut t = (0, 0, 0);
        for p in self.views.values() {
            match activity(&p.meta) {
                Activity::Working => t.0 += 1,
                Activity::Needs | Activity::Parked => t.1 += 1,
                Activity::Done => t.2 += 1,
                _ => {}
            }
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_continued_thread_never_takes_over_auto_or_bypass() {
        assert_eq!(
            carried_mode("claude", "auto"),
            ("default".into(), Some("auto".into()))
        );
        assert_eq!(
            carried_mode("claude", BYPASS),
            ("default".into(), Some(BYPASS.into()))
        );
        assert_eq!(
            carried_mode("codex", "default"),
            ("untrusted".into(), Some("default".into()))
        );
        assert_eq!(carried_mode("claude", "plan"), ("plan".into(), None));
        assert_eq!(
            carried_mode("codex", "read-only"),
            ("read-only".into(), None)
        );
    }
}

use std::collections::HashMap;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command as ProcessCommand, ExitStatus, Stdio};
use std::sync::mpsc::SyncSender;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ratatui::layout::Rect;

use crate::config::{Config, Preset};
use crate::layout::{Node, PaneId, inner, workspace_name};
use crate::proto::{
    AgentState, Command, NotifyMsg, PROTOCOL_VERSION, ResizeReport, RingKind, ServerMsg,
    Subscription, WorkspaceId, WorkspaceMeta, WorktreeMeta,
};
use crate::transport;

use super::agent;
use super::claude::{self, ClaudeFiles};
use super::client::Client;
use super::session::{Session, SpawnSpec};
use super::{ClientId, ServerEvent};

/// Why a client inside a pane can't answer, start, configure, purge or search agents.
pub(super) const IN_PANE: &str = "refused inside a perch pane: a process a pane started must not \
     answer, start, configure, purge or search agents. Use a perch client outside perch (a program \
     started from a pane, such as a tmux server, counts as inside)";

/// Why a client inside a pane can't create or remove worktrees (#40).
pub(super) const IN_PANE_WORKTREE: &str = "refused inside a perch pane: a process a pane started \
     must not create or remove git worktrees. Use a perch client outside perch (a program started \
     from a pane, such as a tmux server, counts as inside)";

const DEFAULT_NOMINAL: Rect = Rect::new(0, 0, 160, 48);
const OUTPUT_FRAME_BYTES: usize = 64 * 1024;
/// Minimum time between PTY resizes caused by a change of size owner.
pub(super) const OWNER_DEBOUNCE: Duration = Duration::from_millis(300);

/// What one attached client looks at and the pane sizes its layout wants.
#[derive(Default)]
struct ClientView {
    focus: Option<PaneId>,
    window_focused: bool,
    sizes: HashMap<PaneId, (u16, u16)>,
}

/// Which client sizes a pane's PTY, like tmux `window-size latest`.
#[derive(Default)]
struct Sizing {
    owner: Option<ClientId>,
    /// Last PTY resize caused by an ownership change.
    flipped: Option<Instant>,
    /// When a debounced ownership resize is applied.
    due: Option<Instant>,
}

pub(super) struct Workspace {
    pub(super) id: WorkspaceId,
    pub name: Option<String>,
    pub root: Node,
    /// Last focused pane, used for workspace metadata and request defaults.
    pub focus: PaneId,
    /// Last outer area reported by the client, used for agent placement.
    pub nominal: Rect,
    /// The git worktree perch created for this workspace (#40).
    pub worktree: Option<WorktreeMeta>,
}

pub(super) struct Server {
    pub(super) cfg: Config,
    pub(super) panes: HashMap<PaneId, Session>,
    pub(super) workspaces: Vec<Workspace>,
    pub(super) archived_workspaces: HashMap<WorkspaceId, Workspace>,
    pub(super) focused: Option<PaneId>,
    claude: ClaudeFiles,
    next_pane: PaneId,
    pub(super) events: SyncSender<ServerEvent>,
    pub(super) clients: HashMap<ClientId, Client>,
    views: HashMap<ClientId, ClientView>,
    sizing: HashMap<PaneId, Sizing>,
    /// The client that most recently typed or focused its window.
    active_client: Option<ClientId>,
    pending_output: HashMap<PaneId, Vec<u8>>,
    pub(super) socket: PathBuf,
    pub(super) env: String,
    instance: String,
    pub(super) last_info: Instant,
    pub(super) rev: u64,
    /// An agent's meters moved without anything else to publish: they go out
    /// (and to the store) with the next once-a-second refresh.
    pub(super) meters_dirty: bool,
    /// Plan usage per provider and the free resets (#65).
    pub(super) usage: super::usage::UsageBook,
    /// The agent event store; None in tests and when it couldn't be opened.
    pub(super) store: Option<super::store::Store>,
    /// Folders whose project settings agent panes load.
    pub(super) trust: super::trust::TrustedFolders,
    /// Scheduled agents and their runs (#26).
    pub(super) schedules: super::schedules::Schedules,
    /// Watchers and their items (#30).
    pub(super) watchers: super::watchers::Watchers,
    /// A fixed wall clock in ms (tests); None reads the system clock.
    pub(super) clock: Option<u64>,
    /// Local time for schedules and reset times (tests use UTC).
    pub(super) zone: super::cron::Zone,
    /// The search thread, started by the first search (#29).
    pub(super) searcher: Option<super::search::Searcher>,
    pub(super) memory: super::memory::Memory,
    pub(super) worktree_conflicts_running: bool,
    pub(super) worktree_envs: super::worktree_env::WorktreeEnvironments,
    /// A setup check is running (#35): one at a time.
    pub(super) setup_busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The vetted packages and runtime addresses (#79).
    pub(crate) installer: super::install::Installer,
    /// Installing the speech engine and its models (#72).
    pub(super) whisper: super::dictation::setup::Setup,
    pub(super) profile_dir: PathBuf,
    /// Agent turns each room has left before it waits for the user (#36), by
    /// the thread's agent id. Memory only: after a restart a room waits.
    pub(super) rooms: std::collections::HashMap<String, u8>,
    /// The config.toml setup writes (#35).
    pub(super) config_file: PathBuf,
    /// Web Push subscriptions and the sender for them and ntfy (#35).
    pub(super) push: super::push::Push,
}

impl Server {
    pub fn new(
        cfg: Config,
        events: SyncSender<ServerEvent>,
        socket: PathBuf,
        env: String,
        claude: ClaudeFiles,
    ) -> Self {
        // Tests never write the user's config.
        let config_file = match cfg!(test) {
            true => socket.with_file_name("config.toml"),
            false => crate::config::config_path(),
        };
        let whisper = super::dictation::setup::Setup::new(&cfg.dictation, &config_file);
        Self {
            whisper,
            cfg,
            panes: HashMap::new(),
            workspaces: Vec::new(),
            archived_workspaces: HashMap::new(),
            claude,
            next_pane: 1,
            events,
            clients: HashMap::new(),
            views: HashMap::new(),
            sizing: HashMap::new(),
            active_client: None,
            pending_output: HashMap::new(),
            focused: None,
            socket,
            env,
            instance: format!(
                "{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ),
            last_info: Instant::now() - Duration::from_secs(10),
            rev: 1,
            meters_dirty: false,
            usage: Default::default(),
            store: None,
            trust: Default::default(),
            schedules: Default::default(),
            watchers: Default::default(),
            clock: None,
            zone: super::cron::local,
            searcher: None,
            memory: Default::default(),
            worktree_conflicts_running: false,
            worktree_envs: Default::default(),
            setup_busy: Default::default(),
            installer: Default::default(),
            profile_dir: crate::config::config_dir().join("profiles"),
            rooms: Default::default(),
            config_file,
            push: Default::default(),
        }
    }

    /// This daemon's folder for the persona files of its profile sessions
    /// (#34), in the private runtime dir next to the socket.
    pub(super) fn prompt_dir(&self) -> PathBuf {
        super::profiles::prompt_dir(&self.socket)
    }

    pub(super) fn next_pane(&self) -> PaneId {
        self.next_pane
    }

    /// The id from `next_pane` is taken.
    pub(super) fn claim_pane_id(&mut self, id: PaneId) {
        self.next_pane = self.next_pane.max(id + 1);
    }

    pub(super) fn nominal(&self, workspace: usize) -> Rect {
        self.workspaces
            .get(workspace)
            .map_or(DEFAULT_NOMINAL, |w| w.nominal)
    }

    pub fn add_workspace(&mut self, id: PaneId, name: Option<String>, nominal: Rect) -> usize {
        self.workspaces.push(Workspace {
            id,
            name,
            root: Node::Leaf(id),
            focus: id,
            nominal,
            worktree: None,
        });
        self.workspaces.len() - 1
    }

    pub fn focus(&mut self, pane: PaneId) {
        let Some(wi) = self.ws_of(pane) else { return };
        self.focused = Some(pane);
        if self.workspaces[wi].focus != pane {
            self.workspaces[wi].focus = pane;
            self.publish_state();
        }
    }

    pub(super) fn active_workspace(&self) -> usize {
        self.focused.and_then(|id| self.ws_of(id)).unwrap_or(0)
    }

    /// A client looked at a ring. Without `dismiss`, it only counts when the
    /// client's focused pane is this one and its window has focus.
    pub fn ack_ring(&mut self, client: ClientId, pane: PaneId, dismiss: bool) {
        let looking = self
            .views
            .get(&client)
            .is_some_and(|v| v.window_focused && v.focus == Some(pane));
        if !(dismiss || looking) {
            return;
        }
        if self
            .panes
            .get_mut(&pane)
            .and_then(|p| p.ring.take())
            .is_some()
        {
            self.publish_state();
        }
    }

    pub fn client_focus(
        &mut self,
        client: ClientId,
        pane: PaneId,
        window_focused: bool,
        now: Instant,
    ) {
        if let Some(view) = self.views.get_mut(&client) {
            view.focus = Some(pane);
            view.window_focused = window_focused;
        }
        self.focus(pane);
        if window_focused {
            self.claim(client, pane, now);
        }
    }

    pub fn client_input(&mut self, client: ClientId, pane: PaneId, bytes: &[u8], now: Instant) {
        self.claim(client, pane, now);
        let outside = !self.client_in_pane(client);
        self.input_as(pane, bytes, outside);
    }

    /// Whether `client` runs inside a pane, so may not answer, start or
    /// configure agents.
    pub(super) fn client_in_pane(&self, client: ClientId) -> bool {
        self.clients.get(&client).is_some_and(Client::in_pane)
    }

    /// Input from `client` without claiming the pane's size.
    #[cfg(test)]
    pub fn input_as_client(&mut self, client: ClientId, pane: PaneId, bytes: &[u8]) {
        let outside = !self.client_in_pane(client);
        self.input_as(pane, bytes, outside);
    }

    #[cfg(test)]
    pub fn input(&mut self, pane: PaneId, bytes: &[u8]) {
        self.input_as(pane, bytes, true);
    }

    /// Typed input. `outside`: from a client outside every pane, which may
    /// answer an agent's requests with `/allow` and the like.
    fn input_as(&mut self, pane: PaneId, bytes: &[u8], outside: bool) {
        if self.panes.get(&pane).is_some_and(|p| p.agent.is_some()) {
            self.agent_typed(pane, bytes, outside);
            return;
        }
        let Some(p) = self.panes.get_mut(&pane) else {
            return;
        };
        let cleared = p.ring.take().is_some();
        if p.exited.is_none() && bytes.contains(&b'\r') {
            p.idle_armed = true;
        }
        p.write(bytes);
        if cleared {
            self.publish_state();
        }
    }

    /// The attached client whose reports size this pane, if any.
    pub(super) fn owner(&self, pane: PaneId) -> Option<ClientId> {
        self.sizing
            .get(&pane)
            .and_then(|s| s.owner)
            .filter(|c| self.clients.contains_key(c))
    }

    /// Unowned panes follow the most recently active client. Only when no
    /// attached client was ever active does any client's report apply.
    fn may_size(&self, client: ClientId, pane: PaneId) -> bool {
        match self.owner(pane) {
            Some(owner) => owner == client,
            None => self
                .active_client
                .filter(|c| self.clients.contains_key(c))
                .is_none_or(|c| c == client),
        }
    }

    /// The client became active in `pane` and takes its size. Resizes caused
    /// by ownership changes are at least OWNER_DEBOUNCE apart.
    fn claim(&mut self, client: ClientId, pane: PaneId, now: Instant) {
        if !self.panes.contains_key(&pane) || !self.clients.contains_key(&client) {
            return;
        }
        self.active_client = Some(client);
        let sizing = self.sizing.entry(pane).or_default();
        if sizing.owner == Some(client) {
            return;
        }
        sizing.owner = Some(client);
        let resized = match (sizing.due, sizing.flipped) {
            (Some(_), _) => false,
            (None, Some(at)) if now < at + OWNER_DEBOUNCE => {
                sizing.due = Some(at + OWNER_DEBOUNCE);
                false
            }
            (None, _) => self.fit_owner(pane, now),
        };
        if resized {
            self.publish_state();
        } else {
            self.announce_size(pane, now);
        }
    }

    /// Resize the PTY to the owner's last reported size for it.
    fn fit_owner(&mut self, pane: PaneId, now: Instant) -> bool {
        let Some(owner) = self.owner(pane) else {
            return false;
        };
        let Some(&(rows, cols)) = self.views.get(&owner).and_then(|v| v.sizes.get(&pane)) else {
            return false;
        };
        let resized = self.resize_pty(pane, rows, cols, now);
        if resized && let Some(sizing) = self.sizing.get_mut(&pane) {
            sizing.flipped = Some(now);
        }
        resized
    }

    /// Apply ownership resizes whose debounce has run out.
    pub fn resize_due(&mut self, now: Instant) {
        let due: Vec<PaneId> = self
            .sizing
            .iter()
            .filter(|(_, s)| s.due.is_some_and(|due| due <= now))
            .map(|(&id, _)| id)
            .collect();
        let mut changed = false;
        for pane in due {
            self.sizing.get_mut(&pane).unwrap().due = None;
            changed |= self.fit_owner(pane, now);
        }
        if changed {
            self.publish_state();
        }
    }

    pub fn next_due(&self) -> Option<Instant> {
        self.sizing.values().filter_map(|s| s.due).min()
    }

    pub fn resize(&mut self, client: ClientId, report: ResizeReport, now: Instant) {
        let Some(wi) = self.workspaces.iter().position(|ws| ws.id == report.ws) else {
            return;
        };
        if let Some(view) = self.views.get_mut(&client) {
            for size in &report.panes {
                view.sizes.insert(size.id, (size.rows, size.cols));
            }
        }
        if self.may_size(client, self.workspaces[wi].focus) {
            self.workspaces[wi].nominal = report.area.into();
        }
        let mut changed = false;
        for size in report.panes {
            // A pending ownership resize picks up the latest report when due.
            if self.workspaces[wi].root.contains(size.id)
                && self.may_size(client, size.id)
                && self.sizing.get(&size.id).is_none_or(|s| s.due.is_none())
            {
                changed |= self.resize_pty(size.id, size.rows, size.cols, now);
            }
        }
        if changed {
            self.publish_state();
        }
    }

    /// Resize the PTY and its parser, and tell clients in stream order.
    fn resize_pty(&mut self, pane: PaneId, rows: u16, cols: u16, now: Instant) -> bool {
        if !self
            .panes
            .get_mut(&pane)
            .is_some_and(|p| p.resize(rows, cols))
        {
            return false;
        }
        // Queue the resize at the same byte boundary that the server parser
        // used, including bytes still awaiting coalescing.
        self.flush_pane(pane, now);
        self.announce_size(pane, now);
        true
    }

    fn announce_size(&mut self, pane: PaneId, now: Instant) {
        let Some(p) = self.panes.get(&pane) else {
            return;
        };
        let (rows, cols) = p.size;
        let message = ServerMsg::Size {
            pane,
            rows,
            cols,
            epoch: p.epoch,
            owner: self.owner(pane),
        };
        self.stream(pane, &message, now);
    }

    pub fn command(&mut self, client: ClientId, command: Command) -> Result<(), String> {
        if matches!(
            command,
            Command::NewAgent { .. }
                | Command::AgentSetMode { .. }
                | Command::AgentSetModel { .. }
                | Command::AgentAnswer { .. }
                | Command::TrustFolder { .. }
                | Command::AgentHandoff { .. }
                | Command::AgentResume { .. }
                | Command::AgentBrief { .. }
                | Command::AgentFork { .. }
                | Command::UsageReset { .. }
                | Command::SetupSignIn { .. }
                | Command::AgentThread { .. }
                | Command::AgentQueue { .. }
        ) && self.client_in_pane(client)
        {
            return Err(IN_PANE.into());
        }
        match command {
            Command::NewWorkspace {
                preset,
                cwd_from,
                area,
                if_empty,
                cwd,
                argv,
                worktree,
            } => {
                if worktree.is_some() {
                    // Answered by a worker thread (`client_cmd`).
                    return Err("worktree workspaces are created through client_cmd".into());
                }
                if if_empty && !self.workspaces.is_empty() {
                    return Ok(());
                }
                let area = Rect::from(area);
                let r = inner(area);
                let cwd = cwd.or_else(|| match argv.is_none() && self.agent_preset(&preset) {
                    true => self.pane_cwd(cwd_from),
                    false => self.focused_cwd(cwd_from),
                });
                let rows = r.height.max(10);
                let cols = r.width.max(20);
                let pane = if let Some(argv) = argv {
                    let custom = Preset {
                        name: preset,
                        command: argv,
                        claude_hooks: false,
                        env: Default::default(),
                        ..Preset::default()
                    };
                    self.spawn_preset(custom, cwd, rows, cols, None, None, None)?
                } else {
                    self.spawn(&preset, cwd, rows, cols)?
                };
                let wi = self.add_workspace(pane, None, area);
                self.own(client, pane);
                self.spawned(pane, wi, true, false);
            }
            Command::SetupSignIn { target, area } => {
                let preset = self.sign_in_preset(&target)?;
                let area = Rect::from(area);
                let r = inner(area);
                let home = dirs::home_dir();
                let pane = self.spawn_preset(
                    preset,
                    home,
                    r.height.max(10),
                    r.width.max(20),
                    None,
                    None,
                    None,
                )?;
                let wi = self.add_workspace(pane, None, area);
                self.own(client, pane);
                self.spawned(pane, wi, true, false);
            }
            Command::Split {
                pane,
                preset,
                split,
                rows,
                cols,
            } => {
                let wi = self.ws_of(pane).ok_or_else(|| format!("no pane {pane}"))?;
                let cwd = match self.agent_preset(&preset) {
                    true => self.pane_cwd(Some(pane)),
                    false => self.focused_cwd(Some(pane)),
                };
                let cwd = self.in_worktree(wi, cwd);
                let id = self.spawn(&preset, cwd, rows, cols)?;
                self.workspaces[wi].root.split(pane, id, split);
                self.own(client, id);
                self.spawned(id, wi, true, false);
            }
            Command::Close { pane } => self.close_pane(pane),
            Command::CloseWorkspace { .. } => {
                return Err("closing a workspace goes through client_cmd".into());
            }
            Command::Rename { ws, name } => {
                if let Some(workspace) = self.workspaces.iter_mut().find(|w| w.id == ws) {
                    workspace.name = name;
                    self.publish_state();
                }
            }
            Command::ResizeSplit { pane, dir } => {
                if let Some(wi) = self.ws_of(pane) {
                    self.workspaces[wi].root.resize(pane, dir, 0.05);
                    self.publish_state();
                }
            }
            Command::NewAgent {
                provider,
                preset,
                cwd,
                cwd_from,
                model,
                effort,
                prompt,
                area,
                permission_mode,
                confirm_bypass,
                continue_from,
                chat,
            } => {
                let area = Rect::from(area);
                let r = inner(area);
                // Never the daemon's own folder (often home): the given
                // folder, the focused pane's, or no start. A relative
                // folder would resolve against the daemon's own.
                if cwd.as_ref().is_some_and(|c| c.is_relative()) {
                    return Err("an agent needs a full folder path, starting with /".into());
                }
                if chat.is_some() && (cwd.is_some() || cwd_from.is_some()) {
                    return Err("a No folder chat makes its own folder: give no cwd".into());
                }
                let cwd = cwd.or_else(|| self.pane_cwd(cwd_from));
                let made = match chat {
                    Some(chat) => {
                        let title = chat
                            .title
                            .filter(|t| !t.trim().is_empty())
                            .unwrap_or_else(|| super::chats::title_of(prompt.as_deref()));
                        Some(self.new_chat_dir(&title)?)
                    }
                    None => None,
                };
                // A refused start leaves no empty chat folder behind.
                let fail = |e: String| {
                    if let Some(dir) = &made {
                        let _ = std::fs::remove_dir(dir);
                    }
                    e
                };
                let cwd = made.clone().or(cwd);
                let (name, mut spec) = self
                    .resolve_agent(provider, preset, cwd, model)
                    .map_err(fail)?;
                spec.effort = effort.filter(|e| !e.is_empty());
                if let Some(mode) = permission_mode.filter(|m| *m != spec.permission_mode) {
                    spec.choose_mode(&mode, confirm_bypass).map_err(fail)?;
                }
                // Continuing a thread (#57): its brief must be ready, and the
                // prompt (the brief as the person sent it) must go out whole,
                // after the link is marked.
                let place = match continue_from {
                    Some(from) => {
                        self.continue_source(from).map_err(fail)?;
                        let text = prompt.as_deref().unwrap_or("");
                        if text.trim().is_empty() || text.len() > agent::MAX_PROMPT {
                            return Err(fail(
                                "a continued thread starts with its brief as the prompt".into(),
                            ));
                        }
                        Some((from, self.continue_place(from, spec.workdir().as_deref())))
                    }
                    None => None,
                };
                let pane = self
                    .spawn_structured(&name, spec, r.height.max(10), r.width.max(20), None, None)
                    .map_err(fail)?;
                let wi = match place {
                    Some((from, Some(wi))) if self.ws_of(from) == Some(wi) => {
                        self.continue_split(wi, from, pane);
                        wi
                    }
                    _ => self.add_workspace(pane, None, area),
                };
                self.own(client, pane);
                let mut sent = Ok(());
                if let Some((from, _)) = place {
                    self.continue_link(from, pane);
                }
                if let Some(text) = prompt.as_deref().filter(|text| !text.trim().is_empty()) {
                    sent = match place {
                        Some(_) => self.brief_agent_prompt(pane, text),
                        None => self.user_agent_prompt(pane, text),
                    };
                }
                // The new thread exists either way: show it before reporting a send failure.
                self.spawned(pane, wi, true, false);
                sent.map_err(|e| {
                    format!("the new thread started, but its prompt was not sent: {e}")
                })?;
            }
            Command::AgentPrompt { pane, text } => {
                let outside = !self.client_in_pane(client);
                self.client_prompt(pane, &text, outside)?;
            }
            Command::AgentQueue {
                pane,
                action,
                item,
                text,
                to,
            } => self.agent_queue(pane, action, item, text, to)?,
            Command::AgentThread {
                pane,
                agent,
                action,
            } => self.thread_action(pane, &agent, action)?,
            Command::AgentInterrupt { pane } => self.agent_interrupt(pane)?,
            Command::TrustFolder { pane } => self.trust_folder(pane)?,
            Command::AgentSetMode {
                pane,
                mode,
                confirm_bypass,
            } => self.agent_set_mode(pane, &mode, confirm_bypass)?,
            Command::AgentSetModel {
                pane,
                model,
                effort,
            } => self.agent_set_model(pane, model, effort)?,
            Command::AgentHandoff { pane, provider } => {
                self.agent_handoff(pane, &provider, false)?
            }
            Command::AgentResume { pane } => self.agent_resume(pane, false)?,
            Command::AgentBrief { pane } => self.agent_brief(pane)?,
            Command::AgentFork {
                pane,
                agent,
                event,
                replacement,
                revert_files,
            } => self.agent_fork(client, pane, &agent, event, replacement, revert_files)?,
            Command::UsageReset {
                provider,
                account,
                expect,
            } => self.usage_reset(&provider, &account, expect)?,
            Command::AgentAnswer {
                pane,
                request_id,
                tool_use_id,
                decision,
                suggestion,
                message,
                full_view,
            } => self.answer_request(
                pane,
                &request_id,
                tool_use_id.as_deref(),
                decision,
                suggestion,
                message.as_deref(),
                full_view,
            )?,
            Command::SetRatio { ws, path, ratio } => {
                let workspace = self
                    .workspaces
                    .iter_mut()
                    .find(|w| w.id == ws)
                    .ok_or_else(|| format!("no workspace {ws}"))?;
                if !workspace.root.set_ratio(&path, ratio) {
                    return Err(format!("no split at \"{path}\" in workspace {ws}"));
                }
                self.publish_state();
            }
        }
        Ok(())
    }

    /// The client created the pane at its own layout's size.
    pub(super) fn own(&mut self, client: ClientId, pane: PaneId) {
        if self.clients.contains_key(&client) {
            self.active_client = Some(client);
            self.sizing.entry(pane).or_default().owner = Some(client);
        }
    }

    pub(super) fn spawned(&mut self, pane: PaneId, wi: usize, activate: bool, agent: bool) {
        if activate {
            self.focused = Some(pane);
            self.workspaces[wi].focus = pane;
        }
        self.publish_state();
        self.send(ServerMsg::Spawned {
            pane,
            activate,
            agent,
        });
    }

    pub fn attach(&mut self, id: ClientId, client: Client) {
        self.clients.insert(id, client);
        self.views.insert(id, ClientView::default());
        self.send_to(
            id,
            ServerMsg::Welcome {
                proto: PROTOCOL_VERSION,
                version: env!("CARGO_PKG_VERSION").into(),
                env: self.env.clone(),
                client_id: id,
                instance: self.instance.clone(),
                features: vec![
                    "agents".into(),
                    "schedules".into(),
                    "watchers".into(),
                    "files".into(),
                    "worktrees".into(),
                    "diff".into(),
                    "usage".into(),
                    "rooms".into(),
                    "threads".into(),
                    "thread_forks".into(),
                    "composer".into(),
                    "chats".into(),
                ],
                chats_dir: self.chats_dir().ok().map(|d| d.display().to_string()),
            },
        );
        self.send_to(id, self.state_message());
    }

    pub fn subscribe(&mut self, id: ClientId, panes: Vec<Subscription>) {
        let Some(client) = self.clients.get_mut(&id) else {
            return;
        };
        for pane in panes {
            if self.panes.contains_key(&pane.id) {
                client.subscribe(pane.id, pane.resume);
            }
        }
    }

    pub fn unsubscribe(&mut self, id: ClientId, panes: Vec<PaneId>) {
        if let Some(client) = self.clients.get_mut(&id) {
            for pane in panes {
                client.unsubscribe(pane);
            }
        }
    }

    pub fn detach(&mut self, id: ClientId) {
        self.clients.remove(&id);
        self.schedules.watchers.remove(&id);
        self.watchers.subscribers.remove(&id);
        self.forget_client(id);
    }

    /// Panes the client owned keep their size until another client claims them.
    fn forget_client(&mut self, id: ClientId) {
        self.views.remove(&id);
        if self.active_client == Some(id) {
            self.active_client = None;
        }
        let mut unowned = Vec::new();
        for (&pane, sizing) in &mut self.sizing {
            if sizing.owner == Some(id) {
                sizing.owner = None;
                unowned.push(pane);
            }
        }
        for pane in unowned {
            self.announce_size(pane, Instant::now());
        }
    }

    /// The pane of a port preview capability and its first process (#47).
    pub fn preview_target(&self, cap: &str) -> Option<(PaneId, u32)> {
        self.panes.iter().find_map(|(id, pane)| {
            let cap_ok = pane
                .preview
                .as_ref()
                .is_some_and(|own| super::ports::matches(own, cap));
            // An exited pane's pid may belong to another process by now.
            let live = pane.exited.is_none();
            (cap_ok && live)
                .then(|| pane.pid().map(|pid| (*id, pid)))
                .flatten()
        })
    }

    /// New preview capabilities for every pane: a device that was dropped
    /// may know the old ones. Dev servers started with the old base path
    /// need a restart in a new pane.
    fn rotate_previews(&mut self) {
        for pane in self.panes.values_mut() {
            if pane.preview.is_some() {
                pane.preview = crate::proto::PaneToken::generate().ok();
            }
        }
    }

    /// The paired device client `id` connected as, if any.
    pub fn client_device(&self, id: ClientId) -> Option<String> {
        self.clients.get(&id)?.device().map(str::to_owned)
    }

    /// Close every connection of a revoked device.
    pub fn drop_device(&mut self, device: &str) {
        self.rotate_previews();
        if let Err(error) = self.push.forget_device(device) {
            eprintln!("perch: dropping push subscriptions of {device}: {error:#}");
        }
        let ids: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, client)| client.device() == Some(device))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.detach(id);
        }
    }

    /// Drop every paired device's connection (remote access turned off).
    pub fn drop_devices(&mut self) {
        self.rotate_previews();
        let ids: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, client)| client.device().is_some())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.detach(id);
        }
    }

    /// Pids of the processes the panes started, exited ones included: their
    /// orphans keep the session.
    pub fn pane_pids(&self) -> Vec<u32> {
        self.panes.values().filter_map(Session::pid).collect()
    }

    pub fn has_client(&self, id: ClientId) -> bool {
        self.clients.contains_key(&id)
    }

    pub fn should_exit(&self) -> bool {
        // Enabled schedules keep the daemon up to start their runs.
        self.cfg.server.exit_when_empty
            && self.next_pane > 1
            && self.panes.is_empty()
            && !self.schedules.list.iter().any(|s| s.spec.enabled)
            && !self.watchers.keeps_daemon()
    }

    pub fn send_to(&mut self, id: ClientId, message: ServerMsg) {
        if let Some(client) = self.clients.get_mut(&id)
            && let Ok(frame) = transport::encode_server(&message)
        {
            client.control(&message, &frame);
        }
    }

    fn send(&mut self, message: ServerMsg) {
        if !self.clients.is_empty()
            && let Ok(frame) = transport::encode_server(&message)
        {
            for client in self.clients.values_mut() {
                client.control(&message, &frame);
            }
        }
    }

    pub(super) fn publish_state(&mut self) {
        self.rev += 1;
        if !self.clients.is_empty() {
            self.send(self.state_message());
        }
    }

    fn attached_clients(&self) -> u32 {
        self.clients.values().filter(|c| !c.in_pane()).count() as u32
    }

    pub(super) fn state_message(&self) -> ServerMsg {
        ServerMsg::State {
            rev: self.rev,
            workspaces: self
                .workspaces
                .iter()
                .map(|ws| WorkspaceMeta {
                    id: ws.id,
                    name: ws.name.clone(),
                    root: ws.root.clone(),
                    focus: ws.focus,
                    worktree: ws.worktree.clone(),
                })
                .collect(),
            panes: self.panes.values().map(Session::meta).collect(),
            usage: self.usage_list(),
            clients: self.attached_clients(),
        }
    }

    /// `config_set` from a client. Presets decide what agents run, so a
    /// client inside a pane may not change them.
    pub fn config_set(&mut self, client: ClientId, cfg: Config) {
        if self.client_in_pane(client) {
            self.send_to(
                client,
                ServerMsg::Error {
                    message: IN_PANE.into(),
                },
            );
            return;
        }
        // Presets belong to the daemon since the Providers tab (#76): a
        // client's copy may be stale (an env value removed, a preset switched
        // off or added since), so only the settings it edits are taken.
        let mut cfg = cfg;
        cfg.presets = self.cfg.presets.clone();
        // So do MCP servers and hidden skills (#84): a client never has the
        // secret values to send back.
        cfg.mcp = self.cfg.mcp.clone();
        cfg.skills = self.cfg.skills.clone();
        self.update_config(cfg);
    }

    pub fn update_config(&mut self, cfg: Config) {
        self.cfg.agents = cfg.agents;
        self.cfg.schedules = cfg.schedules;
        self.cfg.rings = cfg.rings;
        self.cfg.presets = cfg.presets;
        self.cfg.mcp = cfg.mcp;
        self.cfg.skills = cfg.skills;
        self.cfg.default_preset = cfg.default_preset;
        self.cfg.scrollback = cfg.scrollback;
        self.cfg.close_on_clean_exit = cfg.close_on_clean_exit;
        self.cfg.notify.command = cfg.notify.command;
        self.cfg.inherit_cwd = cfg.inherit_cwd;
        self.apply_continue_at();
        self.publish_state();
    }

    /// The folder of pane `focused`, without falling back to the daemon's:
    /// what an agent pane starts in when it is given none.
    pub fn pane_cwd(&self, focused: Option<PaneId>) -> Option<PathBuf> {
        focused
            .and_then(|p| self.panes.get(&p))
            .and_then(|p| p.cwd.clone())
    }

    /// Whether preset `name` starts an agent pane.
    pub fn agent_preset(&self, name: &str) -> bool {
        self.cfg.preset(name).is_some_and(|p| p.agent.is_some())
    }

    pub fn focused_cwd(&self, focused: Option<PaneId>) -> Option<PathBuf> {
        let here = || std::env::current_dir().ok();
        if !self.cfg.inherit_cwd {
            return here();
        }
        focused
            .and_then(|p| self.panes.get(&p))
            .and_then(|p| p.cwd.clone())
            .or_else(here)
    }

    pub fn spawn(
        &mut self,
        preset_name: &str,
        cwd: Option<PathBuf>,
        rows: u16,
        cols: u16,
    ) -> Result<PaneId, String> {
        self.spawn_with(preset_name, cwd, rows, cols, None, None, None)
    }

    /// The port range and `.env` values of the linked worktree at `cwd`, added
    /// to `env`. Best effort: a pane starts without what can't be had, and the
    /// second value says what that was.
    pub(super) fn worktree_environment(
        &mut self,
        cwd: Option<&std::path::Path>,
        env: &mut Vec<(String, String)>,
    ) -> (
        Option<std::sync::Arc<super::worktree_env::WorktreeEnvironment>>,
        Option<String>,
    ) {
        let allocation = match self.socket.parent() {
            Some(runtime) => self.worktree_envs.for_dir(runtime, cwd),
            None => Err(anyhow::anyhow!("missing socket directory")),
        };
        let allocation = match allocation {
            Ok(Some(allocation)) => allocation,
            Ok(None) => return (None, None),
            Err(err) => return (None, Some(format!("no worktree ports: {err:#}"))),
        };
        let keys = &self.cfg.worktrees.env_keys;
        let trusted = if keys.is_empty() {
            false
        } else {
            self.trust.reload();
            self.trust.contains(allocation.root())
                && cwd.is_some_and(|cwd| self.trust.contains(cwd))
        };
        let warnings = allocation.append(env, keys, trusted);
        let warning = (!warnings.is_empty()).then(|| warnings.join("; "));
        (Some(allocation), warning)
    }

    /// Start a pane from a preset. `task` is handed to the agent as its first
    /// prompt, `command` replaces the preset's command (run through $SHELL).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn spawn_with(
        &mut self,
        preset_name: &str,
        cwd: Option<PathBuf>,
        rows: u16,
        cols: u16,
        task: Option<&str>,
        command: Option<&str>,
        parent: Option<PaneId>,
    ) -> Result<PaneId, String> {
        let preset = self
            .cfg
            .preset(preset_name)
            .cloned()
            .ok_or_else(|| format!("no preset named '{preset_name}'"))?;
        self.spawn_preset(preset, cwd, rows, cols, task, command, parent)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_preset(
        &mut self,
        preset: Preset,
        cwd: Option<PathBuf>,
        rows: u16,
        cols: u16,
        task: Option<&str>,
        command: Option<&str>,
        parent: Option<PaneId>,
    ) -> Result<PaneId, String> {
        if let Some(provider) = preset.agent.clone()
            && command.is_none()
        {
            let spec = self.agent_spec(&preset, provider, cwd, None);
            return self.spawn_structured(&preset.name, spec, rows, cols, parent, task);
        }
        let preset_name = &preset.name;
        let mut argv = match command {
            Some(c) => {
                let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
                vec![shell, "-c".into(), c.to_string()]
            }
            None => preset.command.clone(),
        };
        if let Some(t) = task.filter(|t| !t.trim().is_empty()) {
            if argv.is_empty() {
                return Err(format!(
                    "preset '{preset_name}' is a plain shell, it can't take a task (use command)"
                ));
            }
            argv.push(t.to_string());
        }
        let is_claude = command.is_none()
            && argv.first().is_some_and(|p| {
                std::path::Path::new(p)
                    .file_name()
                    .is_some_and(|n| n == "claude")
            });
        if is_claude && preset.claude_hooks {
            let files = &self.claude;
            argv.push("--settings".into());
            argv.push(files.settings.display().to_string());
            if let Some(m) = &files.mcp {
                argv.push("--mcp-config".into());
                argv.push(m.display().to_string());
            }
        }
        let mut env: Vec<(String, String)> = preset
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        env.push(("PERCH_SOCKET".into(), self.socket.display().to_string()));
        env.push(("PERCH_ENV".into(), self.env.clone()));
        env.push(("PERCH".into(), "1".into()));
        if let Some(pp) = parent {
            env.push(("PERCH_PARENT".into(), pp.to_string()));
        }
        let (allocation, warning) = self.worktree_environment(cwd.as_deref(), &mut env);
        let preview = super::ports::new_cap(&mut env)?;
        let id = self.next_pane;
        let label = if command.is_some() {
            "command"
        } else {
            preset.name.as_str()
        };
        let mut p = Session::spawn(
            id,
            label,
            SpawnSpec {
                command: &argv,
                cwd: cwd.as_deref(),
                env,
            },
            rows,
            cols,
            self.cfg.scrollback,
            self.events.clone(),
        )
        .map_err(|e| format!("{preset_name}: {e:#}"))?;
        p.parent = parent;
        p.worktree_env = allocation;
        p.preview = Some(preview);
        self.next_pane += 1;
        self.panes.insert(id, p);
        if let Some(warning) = warning {
            let line = format!("\x1b[33mperch: {warning}\x1b[0m\r\n");
            self.output(id, line.into_bytes());
        }
        Ok(id)
    }

    pub fn close_pane(&mut self, id: PaneId) {
        let wi = self.ws_of(id);
        if wi.is_none() && !self.archived(id) {
            return;
        }
        if let Some(mut p) = self.panes.remove(&id) {
            if let (Some(agent), Some(store)) = (p.agent.as_deref(), self.store.as_mut()) {
                store.close_agent(&agent.id, super::agent_panes::now_ms());
            }
            p.kill();
        }
        let removed = match wi {
            Some(wi) => self.detach_pane(id, wi),
            None => self.forget_archived(id),
        };
        if removed.is_some_and(|ws| ws.worktree.is_some())
            && let Err(e) = self.trust.prune_worktrees()
        {
            eprintln!("perch: {e}");
        }
        self.publish_state();
    }

    /// Drop queued output, sizes and subscriptions of a pane that leaves.
    pub(super) fn unwatch(&mut self, id: PaneId) {
        self.pending_output.remove(&id);
        self.sizing.remove(&id);
        for view in self.views.values_mut() {
            view.sizes.remove(&id);
        }
        for client in self.clients.values_mut() {
            client.unsubscribe(id);
            client.agent_unsubscribe(id);
        }
    }

    /// Remove a pane from the active layout, keeping the workspace if it still has other panes.
    pub(super) fn detach_pane(&mut self, id: PaneId, wi: usize) -> Option<Workspace> {
        self.unwatch(id);
        let ws = self.workspaces.remove(wi);
        let removed = if matches!(ws.root, Node::Leaf(_)) {
            Some(ws)
        } else {
            let root = ws
                .root
                .remove(id)
                .expect("a split has at least one other pane");
            let focus = if ws.focus == id {
                let mut ids = vec![];
                root.panes(&mut ids);
                ids[0]
            } else {
                ws.focus
            };
            self.workspaces.insert(wi, Workspace { root, focus, ..ws });
            None
        };
        if self.focused == Some(id) {
            let next = wi.min(self.workspaces.len().saturating_sub(1));
            self.focused = self.workspaces.get(next).map(|w| w.focus);
        }
        removed
    }

    pub(super) fn ws_of(&self, id: PaneId) -> Option<usize> {
        self.workspaces.iter().position(|w| w.root.contains(id))
    }

    pub fn ws_name(&self, i: usize) -> String {
        let ws = &self.workspaces[i];
        let pane = self.panes.get(&ws.focus);
        let title = pane.map(Session::title);
        workspace_name(
            i,
            ws.name.as_deref(),
            pane.zip(title.as_deref())
                .map(|(p, t)| (p.cwd.as_deref(), t)),
        )
    }

    pub fn ws_panes(&self, i: usize) -> Vec<PaneId> {
        let mut v = vec![];
        self.workspaces[i].root.panes(&mut v);
        v
    }

    pub fn output(&mut self, id: PaneId, bytes: Vec<u8>) {
        let rings = &self.cfg.rings;
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let (bell, notes, mut changed) = p.process(&bytes);
        let was_working = p.working;
        if !p.hooked && p.idle_armed && rings.agents.contains(&p.fg) {
            p.working = true;
        }
        let mut ring = None;
        if rings.on_osc
            && let Some((title, body)) = notes.into_iter().last()
        {
            let msg = if body.is_empty() { title } else { body };
            ring = Some(if msg.is_empty() {
                "notification".to_string()
            } else {
                msg
            });
        }
        if ring.is_none() && bell && rings.on_bell {
            ring = Some("bell".into());
        }
        // Hooked agents report through hooks; ignore their duplicate OSCs.
        changed |= was_working != p.working;
        let ring = ring.filter(|_| !p.hooked);
        if let Some(message) = ring.as_ref() {
            p.set_ring(RingKind::Attention, message.clone());
            changed = true;
        }
        if !self.clients.is_empty() {
            let pending = self.pending_output.entry(id).or_default();
            pending.extend(bytes);
            if pending.len() >= OUTPUT_FRAME_BYTES {
                self.flush_streams(Instant::now());
            }
        }
        if changed {
            self.publish_state();
        }
        if ring.is_some() {
            self.fire(id);
        }
    }

    fn stream(&mut self, pane: PaneId, message: &ServerMsg, now: Instant) {
        let frame = transport::encode_server(message).unwrap();
        for client in self.clients.values_mut() {
            client.stream(pane, &frame, now);
        }
    }

    fn flush_pane(&mut self, pane: PaneId, now: Instant) {
        if let Some(bytes) = self.pending_output.remove(&pane) {
            self.stream(
                pane,
                &ServerMsg::Output {
                    pane,
                    offset: self.panes[&pane].offset,
                    bytes,
                },
                now,
            );
        }
    }

    pub fn flush_streams(&mut self, now: Instant) {
        let timed_out: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, client)| client.timed_out(now))
            .map(|(&id, _)| id)
            .collect();
        for id in timed_out {
            self.detach(id);
        }
        for (pane, bytes) in std::mem::take(&mut self.pending_output) {
            let Some(offset) = self.panes.get(&pane).map(|p| p.offset) else {
                continue;
            };
            self.stream(
                pane,
                &ServerMsg::Output {
                    pane,
                    offset,
                    bytes,
                },
                now,
            );
        }
        for client in self.clients.values_mut() {
            client.expire(now);
            for (&pane, session) in &mut self.panes {
                if !client.can_recover() {
                    break;
                }
                let Some(resume) = client.pending(pane) else {
                    continue;
                };
                // A new subscriber also learns who sizes the pane.
                let (rows, cols) = session.size;
                let size = ServerMsg::Size {
                    pane,
                    rows,
                    cols,
                    epoch: session.epoch,
                    owner: self.sizing.get(&pane).and_then(|s| s.owner),
                };
                if let Some(bytes) = resume.and_then(|resume| session.replay(resume)) {
                    client.replay(pane, bytes, session.offset, &size);
                } else if let Some((begin, body)) = session.snapshot() {
                    client.snapshot(pane, &begin, &body, &size);
                }
            }
            client.dispatch();
        }
        self.flush_agents();
    }

    pub fn exited(&mut self, id: PaneId) {
        self.flush_pane(id, Instant::now());
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        let code = p.reap();
        if code == 0 && self.cfg.close_on_clean_exit {
            self.close_pane(id);
        } else {
            p.set_ring(RingKind::Attention, format!("exited with {code}"));
            p.state = AgentState::Exited;
            self.publish_state();
            self.fire(id);
        }
        self.send(ServerMsg::Exited { pane: id, code });
    }

    pub(super) fn notify(&mut self, msg: NotifyMsg) {
        let Some(id) = msg.pane.filter(|p| self.panes.contains_key(p)).or_else(|| {
            self.workspaces
                .get(self.active_workspace())
                .map(|ws| ws.focus)
        }) else {
            return;
        };
        let Some(p) = self.panes.get_mut(&id) else {
            return;
        };
        if msg.hook {
            p.hooked = true;
        }
        // Only a notify that names its pane (token-checked) sets a reply.
        if msg.reply.is_some() && msg.pane == Some(id) {
            p.reply = msg.reply;
        }
        let text = msg.message.unwrap_or_default();
        let ring = match msg.kind.as_str() {
            "attention" => {
                p.set_ring(
                    RingKind::Attention,
                    if text.is_empty() {
                        "needs you".into()
                    } else {
                        text
                    },
                );
                true
            }
            "done" => {
                let text = if text.is_empty() {
                    "done".to_string()
                } else {
                    text
                };
                if p.parent.is_some() {
                    // A spawned agent finishing is its parent's business: no ring,
                    // just the check mark in the sidebar. The parent rings when
                    // it is done with the results.
                    p.last_message = Some(text);
                    p.state = AgentState::Done;
                    p.working = false;
                    p.idle_armed = false;
                    false
                } else {
                    p.set_ring(RingKind::Done, text);
                    true
                }
            }
            "working" => {
                p.working = true;
                p.ring = None;
                p.state = AgentState::Working;
                false
            }
            _ => {
                p.working = false;
                p.ring = None;
                false
            }
        };
        self.publish_state();
        if ring {
            self.fire(id);
        }
    }

    /// Run the daemon's notification command independently of attached clients.
    pub(super) fn fire(&mut self, id: PaneId) {
        let Some(wi) = self.ws_of(id) else { return };
        let Some(ring) = self.panes.get(&id).and_then(|p| p.ring.as_ref()) else {
            return;
        };
        let workspace = self.ws_name(wi);
        let title = format!("perch · {workspace}");
        let message = ring.message.clone();
        let kind = match ring.kind {
            RingKind::Attention => "attention",
            RingKind::Done => "done",
        };
        let cmd = self.cfg.notify.command.trim();
        if !cmd.is_empty() {
            let mut command = ProcessCommand::new("sh");
            command
                .arg("-c")
                .arg(cmd)
                .env("PERCH_TITLE", &title)
                .env("PERCH_MESSAGE", &message)
                .env("PERCH_RING_KIND", kind)
                .env("PERCH_PANE", id.to_string())
                .env("PERCH_WORKSPACE", workspace)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let _ = thread::Builder::new()
                .spawn(move || run_notification(command, Duration::from_secs(10)));
        }
        // Phones get it too, through Web Push and ntfy (#35).
        self.push
            .ring(&self.cfg.notify, &title, &message, Some(id), kind);
        self.send(ServerMsg::Ring {
            pane: id,
            kind: ring.kind,
            title,
            message,
        });
    }

    /// Refresh process info and detect agents that have gone idle.
    pub fn tick(&mut self) {
        self.resume_due();
        self.usage_due();
        self.schedules_due();
        self.watchers_due();
        self.forks_due(Instant::now());
        let mut changed = false;
        if self.last_info.elapsed() >= Duration::from_secs(1) {
            self.last_info = Instant::now();
            self.threads_due();
            for p in self.panes.values_mut() {
                p.refresh_info();
            }
            if std::mem::take(&mut self.meters_dirty) {
                let agents: Vec<PaneId> = self
                    .panes
                    .iter()
                    .filter(|(_, p)| p.agent.is_some())
                    .map(|(id, _)| *id)
                    .collect();
                for pane in agents {
                    self.save_meters(pane);
                }
            }
            changed = true;
        }
        let idle = Duration::from_secs(self.cfg.rings.idle_secs.max(1));
        let mut went_idle = vec![];
        for (id, p) in self.panes.iter_mut() {
            // Agent panes report their state; their screen is not a signal.
            if p.agent.is_some() {
                continue;
            }
            if p.working && p.last_output.is_some_and(|t| t.elapsed() >= idle) {
                // Agents animate while busy, so silence means it stopped. Hooked
                // panes get their ring from the hook; this only ends the spinner
                // (e.g. a turn that died on an API error never sends Stop).
                p.working = false;
                if self.cfg.rings.on_idle && !p.hooked {
                    went_idle.push(*id);
                }
                changed = true;
            }
        }
        for id in &went_idle {
            self.panes
                .get_mut(id)
                .unwrap()
                .set_ring(RingKind::Done, "waiting for you".into());
        }
        if changed {
            self.publish_state();
        }
        for id in went_idle {
            self.fire(id);
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.clients.clear();
        for p in self.panes.values_mut() {
            p.kill();
        }
        claude::remove_claude_files(&self.claude);
    }
}

pub(super) fn run_notification(
    mut command: ProcessCommand,
    timeout: Duration,
) -> io::Result<ExitStatus> {
    // setsid is async-signal-safe and makes the shell the leader of a new
    // process group, so the timeout can also stop commands it launches.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = super::reaper::own(|| command.spawn(), |c| Some(c.id()))?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            // The unreaped child still owns this process group ID.
            unsafe { libc::killpg(child.id() as libc::pid_t, libc::SIGKILL) };
            return child.wait();
        }
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::os::unix::process::ExitStatusExt;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::{self, Receiver};

    use super::super::client::Packet;
    use super::*;
    use crate::proto::{Area, ClientMsg, PaneMeta, PaneSize, Subscription};
    use std::sync::atomic::Ordering;

    const A: ClientId = 1;
    const B: ClientId = 2;

    struct Fixture {
        server: Server,
        pane: PaneId,
        _events: Receiver<ServerEvent>,
        _clients: Vec<(UnixStream, Receiver<Packet>)>,
    }

    /// A server with one pane (10x40) and two attached clients, A and B.
    fn fixture() -> Fixture {
        let (events, rx) = mpsc::sync_channel(1024);
        let missing = std::env::temp_dir().join(format!("perch-sizing-{}", std::process::id()));
        let claude = ClaudeFiles {
            settings: missing.join("settings.json"),
            mcp: None,
        };
        let mut server = Server::new(
            Config::default(),
            events,
            missing.join("test.sock"),
            "test".into(),
            claude,
        );
        let preset = Preset {
            name: "sleep".into(),
            command: vec!["sleep".into(), "30".into()],
            claude_hooks: false,
            env: Default::default(),
            ..Preset::default()
        };
        let pane = server
            .spawn_preset(preset, None, 10, 40, None, None, None)
            .unwrap();
        server.add_workspace(pane, None, Rect::new(0, 0, 42, 12));
        let mut clients = vec![];
        for id in [A, B] {
            let (socket, peer) = UnixStream::pair().unwrap();
            let (writer, packets) = mpsc::sync_channel(1);
            server.attach(
                id,
                Client::new(socket, writer, Arc::new(AtomicBool::new(true))),
            );
            clients.push((peer, packets));
        }
        Fixture {
            server,
            pane,
            _events: rx,
            _clients: clients,
        }
    }

    #[test]
    fn the_state_counts_clients_attached_from_outside_panes() {
        let mut f = fixture();
        let count = |server: &Server| match server.state_message() {
            ServerMsg::State { clients, .. } => clients,
            _ => unreachable!(),
        };
        assert_eq!(count(&f.server), 2);
        let (socket, _peer) = UnixStream::pair().unwrap();
        let (writer, _packets) = mpsc::sync_channel(1);
        let inside =
            Client::new(socket, writer, Arc::new(AtomicBool::new(true))).with_in_pane(true);
        f.server.attach(99, inside);
        assert_eq!(count(&f.server), 2, "a process in a pane is no client");
        f.server.detach(B);
        assert_eq!(count(&f.server), 1);
    }

    impl Fixture {
        fn report(&mut self, client: ClientId, rows: u16, cols: u16, now: Instant) {
            let report = ResizeReport {
                ws: self.pane,
                area: Area {
                    width: cols + 2,
                    height: rows + 2,
                },
                panes: vec![PaneSize {
                    id: self.pane,
                    rows,
                    cols,
                }],
            };
            self.server.resize(client, report, now);
        }

        fn input(&mut self, client: ClientId, now: Instant) {
            self.server.client_input(client, self.pane, b"x", now);
        }

        fn size(&self) -> (u16, u16) {
            self.server.panes[&self.pane].size
        }

        fn epoch(&self) -> u32 {
            self.server.panes[&self.pane].epoch
        }
    }

    #[test]
    fn a_slow_snapshot_is_not_sent_again() {
        let mut f = fixture();
        let (socket, _peer) = UnixStream::pair().unwrap();
        let (writer, packets) = mpsc::sync_channel(4);
        let ready = Arc::new(AtomicBool::new(true));
        f.server
            .attach(3, Client::new(socket, writer, Arc::clone(&ready)));
        // The writer drains the welcome and the state.
        let t0 = Instant::now();
        while packets.try_recv().is_ok() {
            ready.store(true, Ordering::Release);
            f.server.flush_streams(t0);
        }
        ready.store(true, Ordering::Release);
        f.server.subscribe(
            3,
            vec![Subscription {
                id: f.pane,
                resume: None,
            }],
        );
        f.server.flush_streams(t0);
        // The body and the size travel with the snapshot.
        assert_eq!(packets.try_recv().unwrap().rest.len(), 2);
        // The writer is busy with it for longer than a queued frame may wait.
        f.server.flush_streams(t0 + Duration::from_secs(5));
        ready.store(true, Ordering::Release);
        f.server.flush_streams(t0 + Duration::from_secs(6));
        assert!(packets.try_recv().is_err());
    }

    #[test]
    fn input_makes_a_client_the_size_owner() {
        let mut f = fixture();
        let t0 = Instant::now();
        f.report(A, 48, 198, t0);
        f.report(B, 22, 78, t0);
        f.input(A, t0);
        assert_eq!(f.server.owner(f.pane), Some(A));
        assert_eq!(f.size(), (48, 198));

        f.input(B, t0 + OWNER_DEBOUNCE);
        assert_eq!(f.server.owner(f.pane), Some(B));
        assert_eq!(f.size(), (22, 78));
        // The owner's own layout changes apply at once.
        f.report(B, 20, 70, t0 + OWNER_DEBOUNCE);
        assert_eq!(f.size(), (20, 70));
    }

    #[test]
    fn a_watching_client_never_takes_the_size() {
        let mut f = fixture();
        let t0 = Instant::now();
        f.report(A, 48, 198, t0);
        f.input(A, t0);
        for i in 1..5 {
            f.report(B, 22 + i, 78, t0);
        }
        f.server.client_focus(B, f.pane, false, t0);
        assert_eq!(f.server.owner(f.pane), Some(A));
        assert_eq!(f.size(), (48, 198));
        assert_eq!(f.server.workspaces[0].nominal, Rect::new(0, 0, 200, 50));

        // Focusing the pane in a focused window is activity, like typing.
        f.server.client_focus(B, f.pane, true, t0 + OWNER_DEBOUNCE);
        assert_eq!(f.server.owner(f.pane), Some(B));
        assert_eq!(f.size(), (26, 78));
        // The detached owner's panes keep their size.
        f.server.detach(B);
        assert_eq!(f.server.owner(f.pane), None);
        assert_eq!(f.size(), (26, 78));
    }

    #[test]
    fn ownership_flips_within_the_debounce_resize_the_pty_once() {
        let mut f = fixture();
        let t0 = Instant::now();
        f.report(A, 48, 198, t0);
        f.report(B, 22, 78, t0);
        f.input(A, t0);
        let start = f.epoch();

        let t1 = t0 + OWNER_DEBOUNCE;
        f.input(B, t1);
        assert_eq!((f.size(), f.epoch()), ((22, 78), start + 1));
        f.input(A, t1 + Duration::from_millis(100));
        f.input(B, t1 + Duration::from_millis(150));
        f.input(A, t1 + Duration::from_millis(200));
        assert_eq!(f.server.owner(f.pane), Some(A));
        assert_eq!((f.size(), f.epoch()), ((22, 78), start + 1));
        assert_eq!(f.server.next_due(), Some(t1 + OWNER_DEBOUNCE));

        f.server
            .resize_due(t1 + OWNER_DEBOUNCE - Duration::from_millis(1));
        assert_eq!(f.epoch(), start + 1);
        f.server.resize_due(t1 + OWNER_DEBOUNCE);
        assert_eq!((f.size(), f.epoch()), ((48, 198), start + 2));
        assert_eq!(f.server.next_due(), None);
    }

    #[test]
    fn presets_request_lists_names_commands_kinds_and_the_default() {
        let mut f = fixture();
        f.server.cfg.presets = vec![Preset {
            name: "claude".into(),
            command: vec!["claude".into()],
            claude_hooks: true,
            env: Default::default(),
            ..Preset::default()
        }];
        f.server.cfg.default_preset = "claude".into();
        let reply = f.server.request(crate::proto::Request::Presets);
        assert_eq!(
            reply,
            serde_json::json!({
                "ok": true,
                "presets": [{
                    "name": "claude",
                    "command": ["claude"],
                    "agent": null,
                    "permission_mode": null,
                }],
                "default": "claude",
            })
        );
        // The web client sends it as `{"op":"presets"}`.
        let parsed: crate::proto::Request = serde_json::from_str(r#"{"op":"presets"}"#).unwrap();
        assert!(matches!(parsed, crate::proto::Request::Presets));
    }

    #[test]
    fn set_ratio_command_moves_one_split_and_publishes_state() {
        let mut f = fixture();
        let ws = f.server.workspaces[0].id;
        f.server.workspaces[0]
            .root
            .split(f.pane, 99, crate::layout::Split::Horizontal);
        let rev = f.server.rev;
        let set = |path: &str, ratio| Command::SetRatio {
            ws,
            path: path.into(),
            ratio,
        };
        f.server.command(A, set("", 0.7)).unwrap();
        assert!(matches!(
            f.server.workspaces[0].root,
            Node::Split { ratio, .. } if ratio == 0.7
        ));
        assert!(f.server.rev > rev);
        assert!(f.server.command(A, set("a", 0.5)).is_err());
        let missing = Command::SetRatio {
            ws: ws + 100,
            path: String::new(),
            ratio: 0.5,
        };
        assert!(f.server.command(A, missing).is_err());
    }

    #[test]
    fn web_messages_keep_their_wire_shape() {
        let message: ClientMsg = serde_json::from_str(
            r#"{"t":"cmd","id":7,"op":"set_ratio","ws":3,"path":"ab","ratio":0.25}"#,
        )
        .unwrap();
        assert!(matches!(
            message,
            ClientMsg::Cmd { id: 7, command: Command::SetRatio { ws: 3, ref path, ratio } }
                if path == "ab" && ratio == 0.25
        ));
        // Pane metadata from a daemon without `project` still parses, and a
        // pane outside any repository leaves the field out.
        let f = fixture();
        let mut meta = serde_json::to_value(f.server.panes[&f.pane].meta()).unwrap();
        assert!(meta.get("project").is_none());
        meta["project"] = "/src/repo".into();
        let parsed: PaneMeta = serde_json::from_value(meta.clone()).unwrap();
        assert_eq!(parsed.project, Some(PathBuf::from("/src/repo")));
        meta.as_object_mut().unwrap().remove("project");
        assert!(
            serde_json::from_value::<PaneMeta>(meta)
                .unwrap()
                .project
                .is_none()
        );
    }

    #[test]
    fn ring_ack_counts_only_from_a_client_looking_at_the_pane() {
        let mut f = fixture();
        let t0 = Instant::now();
        let ring = |f: &Fixture| f.server.panes[&f.pane].ring.is_some();
        f.server
            .panes
            .get_mut(&f.pane)
            .unwrap()
            .set_ring(RingKind::Attention, "needs you".into());

        f.server.ack_ring(A, f.pane, false);
        f.server.client_focus(B, f.pane, false, t0);
        f.server.ack_ring(B, f.pane, false);
        assert!(ring(&f));

        let rev = f.server.rev;
        f.server.client_focus(A, f.pane, true, t0);
        f.server.ack_ring(A, f.pane, false);
        assert!(!ring(&f));
        // Cleared in the shared state that every client receives.
        assert!(f.server.rev > rev);
        let ServerMsg::State { panes, .. } = f.server.state_message() else {
            unreachable!()
        };
        assert!(panes.iter().all(|p| p.ring.is_none()));

        // Dismissing from the inbox needs no focus.
        f.server
            .panes
            .get_mut(&f.pane)
            .unwrap()
            .set_ring(RingKind::Done, "done".into());
        f.server.ack_ring(B, f.pane, true);
        assert!(!ring(&f));
    }

    #[test]
    fn notify_command_kills_and_reaps_timed_out_child() {
        let mut command = ProcessCommand::new("sleep");
        command.arg("2");
        let status = run_notification(command, Duration::from_millis(50)).unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }
}

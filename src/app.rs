//! TUI state, input handling, layout and terminal notifications.

mod agent;
mod compose;
pub(crate) mod palette;
mod sidebar;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use crate::config::{Config, Palette, shorten_path};
use crate::event::AppEvent;
use crate::keys::{self, KeySpec};
use crate::layout::{self, Dir, PaneId, Split};
use crate::proto::{
    ClientMsg, Command, PaneMeta, PaneSize, ResizeReport, Resume, RingKind, ScheduleMeta,
    ServerMsg, Subscription, WatcherMeta, WorkspaceId, WorkspaceMeta,
};
use crate::settings;
use crate::view::PaneView;

pub use agent::{Activity, HomeDraft, ModeTarget, activity};
pub use sidebar::{SideHit, SideRow, Watch, WatchState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    NewWorkspace,
    Launcher,
    SplitRight,
    SplitDown,
    ClosePane,
    Focus(Dir),
    Resize(Dir),
    Zoom,
    NextWorkspace,
    PrevWorkspace,
    Workspace(usize),
    NextAttention,
    Inbox,
    RenameWorkspace,
    Settings,
    ScrollMode,
    ToggleSidebar,
    FocusSidebar,
    Palette,
    Help,
    ModePicker,
    ContinueThread,
    Home,
    Detach,
    Quit,
}

impl Action {
    pub fn parse(name: &str) -> Option<Action> {
        use Action::*;
        Some(match name {
            "new_workspace" => NewWorkspace,
            "launcher" => Launcher,
            "split_right" => SplitRight,
            "split_down" => SplitDown,
            "close_pane" => ClosePane,
            "focus_left" => Focus(Dir::Left),
            "focus_right" => Focus(Dir::Right),
            "focus_up" => Focus(Dir::Up),
            "focus_down" => Focus(Dir::Down),
            "resize_left" => Resize(Dir::Left),
            "resize_right" => Resize(Dir::Right),
            "resize_up" => Resize(Dir::Up),
            "resize_down" => Resize(Dir::Down),
            "zoom" => Zoom,
            "next_workspace" => NextWorkspace,
            "prev_workspace" => PrevWorkspace,
            "next_attention" => NextAttention,
            "inbox" => Inbox,
            "rename_workspace" => RenameWorkspace,
            "settings" => Settings,
            "scroll_mode" => ScrollMode,
            "toggle_sidebar" => ToggleSidebar,
            "focus_sidebar" => FocusSidebar,
            "palette" => Palette,
            "help" => Help,
            "mode_picker" => ModePicker,
            "continue_thread" => ContinueThread,
            "home" => Home,
            "detach" => Detach,
            "quit" => Quit,
            n => Workspace(
                n.strip_prefix("workspace_")?
                    .parse::<usize>()
                    .ok()?
                    .checked_sub(1)?,
            ),
        })
    }

    /// Caption text for show_keys.
    pub fn label(self) -> String {
        use Action::*;
        match self {
            NewWorkspace => "new workspace".into(),
            Launcher => "launch an agent".into(),
            SplitRight => "split right".into(),
            SplitDown => "split down".into(),
            ClosePane => "close pane".into(),
            Focus(_) => "move focus".into(),
            Resize(_) => "resize pane".into(),
            Zoom => "zoom pane".into(),
            NextWorkspace => "next workspace".into(),
            PrevWorkspace => "previous workspace".into(),
            Workspace(i) => format!("workspace {}", i + 1),
            NextAttention => "jump to the agent that needs you".into(),
            Inbox => "ring inbox".into(),
            RenameWorkspace => "rename workspace".into(),
            Settings => "settings".into(),
            ScrollMode => "scroll back".into(),
            ToggleSidebar => "toggle sidebar".into(),
            FocusSidebar => "walk the sidebar".into(),
            Palette => "command palette".into(),
            Help => "help".into(),
            ModePicker => "permission mode".into(),
            ContinueThread => "continue in a new thread".into(),
            Home => "new agent prompt".into(),
            Detach | Quit => "detach".into(),
        }
    }

    pub fn describe(name: &str) -> &'static str {
        match name {
            "new_workspace" => "new workspace (default preset)",
            "launcher" => "launch a preset (agent picker)",
            "split_right" => "split right",
            "split_down" => "split down",
            "close_pane" => "close pane",
            "focus_left" | "focus_right" | "focus_up" | "focus_down" => "move focus",
            "resize_left" | "resize_right" | "resize_up" | "resize_down" => "resize pane",
            "zoom" => "zoom pane",
            "next_workspace" => "next workspace",
            "prev_workspace" => "previous workspace",
            "next_attention" => "jump to latest ring",
            "inbox" => "notification inbox",
            "rename_workspace" => "rename workspace",
            "settings" => "settings",
            "scroll_mode" => "scroll back",
            "toggle_sidebar" => "show / hide the sidebar",
            "focus_sidebar" => "walk the sidebar with the keys",
            "palette" => "command palette (search everything)",
            "help" => "this help",
            "mode_picker" => "permission mode of the agent",
            "continue_thread" => "continue the agent in a new thread",
            "home" => "new agent prompt (folder, provider, mode)",
            "detach" | "quit" => "detach from perch",
            _ => "switch to workspace",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchTarget {
    NewWorkspace,
    SplitRight,
    SplitDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    ClosePane(PaneId),
    CloseWorkspace(WorkspaceId),
    Quit,
}

pub enum Overlay {
    None,
    Help {
        scroll: u16,
    },
    Settings {
        sel: usize,
        edit: Option<String>,
        dirty: bool,
    },
    Launcher {
        sel: usize,
    },
    Rename {
        buf: String,
    },
    Inbox {
        sel: usize,
    },
    Confirm(Confirm),
    /// Ctrl+K (#98).
    Palette {
        query: String,
        sel: usize,
        /// The item `sel` showed, so Enter runs it even if the list shifted.
        picked: Option<crate::app::palette::Pick>,
    },
    /// The permission mode picker (screen 21).
    Mode {
        target: ModeTarget,
        sel: usize,
    },
    /// Turning Bypass on asks every time (screen 22).
    Bypass {
        target: ModeTarget,
    },
    /// A watcher's or schedule's detail (#98).
    Watch {
        watch: Watch,
        sel: usize,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WsState {
    Idle,
    Working,
    Error,
    Done,
    Attention,
}

pub struct App {
    send: Box<dyn Fn(ClientMsg)>,
    pub cfg: Config,
    pub views: HashMap<PaneId, PaneView>,
    pub workspaces: Vec<WorkspaceMeta>,
    rev: u64,
    connected: bool,
    /// Why the daemon refused a reconnect, printed after the TUI exits.
    pub disconnect_reason: Option<String>,
    reports: HashMap<WorkspaceId, ResizeReport>,
    next_cmd: u64,
    pending_cmd: Option<u64>,
    deferred_input: VecDeque<Event>,
    pub pal: Palette,
    pub active: usize,
    zoom: HashMap<WorkspaceId, PaneId>,
    pub prefix: KeySpec,
    pub prefix_armed: bool,
    prefix_binds: Vec<(KeySpec, Action)>,
    direct_binds: Vec<(KeySpec, Action)>,
    pub overlay: Overlay,
    pub scroll_mode: bool,
    pub flash: Option<(String, Instant, bool)>,
    /// Last hotkey and what it did, shown when show_keys is on.
    /// Chords (each a list of keycaps), what they did, when.
    pub caption: Option<(Vec<Vec<String>>, String, Instant)>,
    pub quit: bool,
    pub outer_focused: bool,
    pub area: Rect,
    pub main_area: Rect,
    pub sidebar_area: Option<Rect>,
    pub status_area: Rect,
    /// Outer rects of the active workspace's panes.
    pub pane_rects: Vec<(PaneId, Rect)>,
    pub sidebar_hits: Vec<(Rect, SideHit)>,
    /// Bytes for the outer terminal (notifications, mode switches).
    pub out: Vec<u8>,
    pub started: Instant,
    /// Agent pane event logs and what the person does in each chat.
    pub logs: HashMap<PaneId, crate::chat::AgentLog>,
    pub chats: HashMap<PaneId, crate::chat::ChatUi>,
    agent_subs: HashSet<PaneId>,
    /// Panes the daemon refused to replay: not asked again until a reconnect.
    agent_refused: HashSet<PaneId>,
    /// The daemon's environment name, from its welcome.
    pub env: String,
    pub home: HomeDraft,
    /// The home prompt was opened over the open workspaces.
    pub home_shown: bool,
    /// Narrow terminal: the sidebar is hidden unless peeked at.
    pub narrow: bool,
    pub sidebar_peek: bool,
    /// The sidebar row the keys are on, while the sidebar has them.
    pub side_sel: Option<(usize, SideHit)>,
    /// What the daemon says it can do.
    features: Vec<String>,
    /// What the agent composer completes.
    composer: compose::Composer,
    pub watchers: Vec<WatcherMeta>,
    pub schedules: Vec<ScheduleMeta>,
    /// Fixed time and clock for snapshot tests.
    pub now_ms: Option<u64>,
    pub clock: Option<String>,
}

impl App {
    pub fn new(cfg: Config, send: impl Fn(ClientMsg) + 'static) -> App {
        let mut app = App {
            send: Box::new(send),
            pal: Palette::from(&cfg.theme),
            cfg,
            views: HashMap::new(),
            workspaces: Vec::new(),
            rev: 0,
            connected: true,
            disconnect_reason: None,
            reports: HashMap::new(),
            next_cmd: 1,
            pending_cmd: None,
            deferred_input: VecDeque::new(),
            active: 0,
            zoom: HashMap::new(),
            prefix: keys::parse_spec("ctrl+b").unwrap(),
            prefix_armed: false,
            prefix_binds: vec![],
            direct_binds: vec![],
            overlay: Overlay::None,
            scroll_mode: false,
            flash: None,
            caption: None,
            quit: false,
            outer_focused: true,
            area: Rect::default(),
            main_area: Rect::default(),
            sidebar_area: None,
            status_area: Rect::default(),
            pane_rects: vec![],
            sidebar_hits: vec![],
            out: vec![],
            started: Instant::now(),
            logs: HashMap::new(),
            chats: HashMap::new(),
            agent_subs: HashSet::new(),
            agent_refused: HashSet::new(),
            env: String::new(),
            home: HomeDraft::default(),
            home_shown: false,
            narrow: false,
            sidebar_peek: false,
            side_sel: None,
            features: vec![],
            composer: Default::default(),
            watchers: vec![],
            schedules: vec![],
            now_ms: None,
            clock: None,
        };
        app.rebuild_keys();
        app
    }

    pub fn rebuild_keys(&mut self) {
        self.prefix = keys::parse_spec(&self.cfg.prefix).unwrap_or_else(|| {
            self.flash(
                format!("bad prefix '{}', using ctrl+b", self.cfg.prefix),
                true,
            );
            keys::parse_spec("ctrl+b").unwrap()
        });
        let build = |table: &std::collections::BTreeMap<String, Vec<String>>,
                     bad: &mut Vec<String>| {
            let mut out = vec![];
            for (name, specs) in table {
                let Some(action) = Action::parse(name) else {
                    bad.push(name.clone());
                    continue;
                };
                for s in specs {
                    match keys::parse_spec(s) {
                        Some(k) => out.push((k, action)),
                        None => bad.push(s.clone()),
                    }
                }
            }
            out
        };
        // Actions newer than a saved config get their default keys.
        let defaults = crate::config::Keys::default();
        for (name, specs) in &defaults.prefix {
            if matches!(
                name.as_str(),
                "mode_picker" | "continue_thread" | "home" | "focus_sidebar" | "palette"
            ) {
                self.cfg
                    .keys
                    .prefix
                    .entry(name.clone())
                    .or_insert_with(|| specs.clone());
            }
        }
        for name in ["toggle_sidebar", "palette"] {
            if let Some(specs) = defaults.direct.get(name) {
                self.cfg
                    .keys
                    .direct
                    .entry(name.into())
                    .or_insert_with(|| specs.clone());
            }
        }
        let mut bad = vec![];
        self.prefix_binds = build(&self.cfg.keys.prefix, &mut bad);
        self.direct_binds = build(&self.cfg.keys.direct, &mut bad);
        if !bad.is_empty() {
            self.flash(
                format!("unknown keys/actions in config: {}", bad.join(", ")),
                true,
            );
        }
    }

    /// False while the link to the daemon is down and being re-established.
    pub fn connected(&self) -> bool {
        self.connected
    }

    pub fn has_feature(&self, name: &str) -> bool {
        self.features.iter().any(|f| f == name)
    }

    pub fn flash(&mut self, msg: impl Into<String>, error: bool) {
        self.flash = Some((msg.into(), Instant::now(), error));
    }

    // ----- panes & workspaces -------------------------------------------

    pub fn ws(&self) -> Option<&WorkspaceMeta> {
        self.workspaces.get(self.active)
    }

    pub fn focused(&self) -> Option<PaneId> {
        self.ws().map(|w| w.focus)
    }

    pub fn scroll_offset(&self, id: PaneId) -> usize {
        self.views.get(&id).map_or(0, |p| p.scroll)
    }

    pub fn is_zoomed(&self, id: PaneId) -> bool {
        self.ws().and_then(|ws| self.zoom.get(&ws.id)) == Some(&id)
    }

    pub fn ws_panes(&self, i: usize) -> Vec<PaneId> {
        let mut panes = vec![];
        self.workspaces[i].root.panes(&mut panes);
        panes
    }

    pub fn ws_name(&self, i: usize) -> String {
        let ws = &self.workspaces[i];
        let pane = self.views.get(&ws.focus);
        layout::workspace_name(
            i,
            ws.name.as_deref(),
            pane.map(|p| (p.meta.cwd.as_deref(), p.title())),
        )
    }

    pub fn ws_state(&self, i: usize) -> WsState {
        self.ws_panes(i)
            .iter()
            .filter_map(|id| self.views.get(id))
            .map(|p| match (&p.meta.ring, p.meta.exited) {
                (Some(r), _) if r.kind == RingKind::Attention => WsState::Attention,
                (Some(_), _) => WsState::Done,
                (None, Some(code)) if code != 0 => WsState::Error,
                _ if p.meta.working => WsState::Working,
                _ => WsState::Idle,
            })
            .max()
            .unwrap_or(WsState::Idle)
    }

    pub fn ws_message(&self, i: usize) -> Option<(&str, bool)> {
        self.ws_panes(i)
            .iter()
            .filter_map(|id| self.views.get(id)?.meta.ring.as_ref())
            .max_by_key(|ring| ring.at)
            .map(|ring| (ring.message.as_str(), true))
            .or_else(|| {
                self.views
                    .get(&self.workspaces[i].focus)?
                    .meta
                    .last_message
                    .as_deref()
                    .map(|m| (m, false))
            })
    }

    /// Agents that need attention come first, newest first in each group.
    pub fn rings(&self) -> Vec<(usize, PaneId)> {
        let mut rings = vec![];
        for wi in 0..self.workspaces.len() {
            for id in self.ws_panes(wi) {
                if let Some(r) = self.views.get(&id).and_then(|p| p.meta.ring.as_ref()) {
                    rings.push((r.kind == RingKind::Attention, r.at, wi, id));
                }
            }
        }
        rings.sort_by_key(|r| std::cmp::Reverse((r.0, r.1)));
        rings
            .into_iter()
            .map(|(_, _, ws, pane)| (ws, pane))
            .collect()
    }

    /// Panes in layout order, each helper right below its parent.
    fn tree(&self, ids: &[PaneId]) -> Vec<(PaneId, usize)> {
        let parent = |id: PaneId| {
            self.views
                .get(&id)
                .and_then(|p| p.meta.parent)
                .filter(|p| ids.contains(p) && *p != id)
        };
        let mut out = vec![];
        fn visit(
            id: PaneId,
            depth: usize,
            ids: &[PaneId],
            parent: &dyn Fn(PaneId) -> Option<PaneId>,
            out: &mut Vec<(PaneId, usize)>,
        ) {
            if out.iter().any(|(o, _)| *o == id) || depth > 8 {
                return;
            }
            out.push((id, depth));
            for &c in ids.iter().filter(|c| parent(**c) == Some(id)) {
                visit(c, depth + 1, ids, parent, out);
            }
        }
        for &id in ids.iter().filter(|id| parent(**id).is_none()) {
            visit(id, 0, ids, &parent, &mut out);
        }
        // A parent cycle would leave panes out; show them flat.
        for &id in ids {
            visit(id, 0, ids, &parent, &mut out);
        }
        out
    }

    pub fn child_count(&self, id: PaneId) -> usize {
        self.views
            .values()
            .filter(|p| p.meta.parent == Some(id) && p.meta.exited.is_none())
            .count()
    }

    /// Commands and requests share their reply ids.
    fn next_id(&mut self) -> u64 {
        let id = self.next_cmd;
        self.next_cmd += 1;
        id
    }

    fn command(&mut self, command: Command) -> u64 {
        let id = self.next_id();
        if !self.connected {
            self.flash("Reconnecting to daemon", true);
            return id;
        }
        self.pending_cmd = Some(id);
        (self.send)(ClientMsg::Cmd { id, command });
        id
    }

    pub fn new_workspace(&mut self, preset: &str) -> u64 {
        self.command(Command::NewWorkspace {
            preset: preset.to_string(),
            cwd_from: self.focused(),
            area: self.main_area.into(),
            if_empty: false,
            cwd: None,
            argv: None,
            worktree: None,
        })
    }

    pub fn start_workspace(&mut self, preset: &str, argv: Option<Vec<String>>) -> u64 {
        self.command(Command::NewWorkspace {
            preset: preset.to_string(),
            cwd_from: None,
            area: self.main_area.into(),
            if_empty: true,
            cwd: std::env::current_dir().ok(),
            argv,
            worktree: None,
        })
    }

    fn split(&mut self, preset: &str, split: Split) {
        let Some(pane) = self.focused() else { return };
        let rect = self
            .pane_rects
            .iter()
            .find(|(id, _)| *id == pane)
            .map(|(_, r)| self.pane_body(*r))
            .unwrap_or(self.main_area);
        let (rows, cols) = match split {
            Split::Horizontal => (rect.height, rect.width / 2),
            Split::Vertical => (rect.height / 2, rect.width),
        };
        self.command(Command::Split {
            pane,
            preset: preset.to_string(),
            split,
            rows,
            cols,
        });
    }

    fn set_active(&mut self, i: usize) {
        if i < self.workspaces.len() {
            self.active = i;
            self.scroll_mode = false;
            self.on_focus();
        }
    }

    fn focus_pane(&mut self, id: PaneId) {
        if let Some(wi) = self.workspaces.iter().position(|ws| ws.root.contains(id)) {
            let ws = &mut self.workspaces[wi];
            if self.zoom.get(&ws.id) != Some(&id) {
                self.zoom.remove(&ws.id);
            }
            ws.focus = id;
            self.set_active(wi);
        }
    }

    fn report_focus(&self) {
        if let Some(pane) = self.focused() {
            (self.send)(ClientMsg::Focus {
                pane,
                window_focused: self.outer_focused,
            });
        }
    }

    /// Focus moved: maybe clear the ring of the pane you now look at.
    fn on_focus(&self) {
        self.report_focus();
        if self.cfg.rings.clear_on_focus
            && let Some(pane) = self.focused()
            && self.views.get(&pane).is_some_and(|p| p.meta.ring.is_some())
        {
            (self.send)(ClientMsg::AckRing {
                pane,
                dismiss: false,
            });
        }
    }

    fn close_pane(&mut self, pane: PaneId) {
        self.command(Command::Close { pane });
    }

    // ----- layout ----------------------------------------------------------

    /// A pane's head line: its first row, less the divider to a right
    /// neighbour.
    pub fn pane_head(&self, rect: Rect) -> Rect {
        let divider = u16::from(rect.right() < self.main_area.right());
        Rect {
            width: rect.width.saturating_sub(divider),
            height: rect.height.min(1),
            ..rect
        }
    }

    /// What a pane shows below its head: the PTY's size.
    pub fn pane_body(&self, rect: Rect) -> Rect {
        let head = self.pane_head(rect);
        Rect {
            y: rect.y + head.height,
            height: rect.height - head.height,
            ..head
        }
    }

    pub fn layout(&mut self, area: Rect) {
        self.area = area;
        let status_h = if area.height > 3 { 1 } else { 0 };
        // Below 100 columns the sidebar collapses; the toggle peeks at it
        // over the panes instead of squeezing them.
        self.narrow = area.width < 100;
        let sw = self.cfg.sidebar.width.min(area.width.saturating_sub(10));
        let show_sidebar = if self.narrow {
            self.sidebar_peek && area.width >= 30
        } else {
            self.cfg.sidebar.visible
        };
        self.sidebar_hits.clear();
        let left = self.cfg.sidebar.position != "right";
        // The column runs the whole height; the status line is under the
        // panes only. As an overlay it leaves the status line alone.
        let body = if show_sidebar && !self.narrow {
            Rect {
                x: if left { area.x + sw } else { area.x },
                width: area.width - sw,
                ..area
            }
        } else {
            area
        };
        self.status_area = Rect {
            y: body.y + body.height - status_h,
            height: status_h,
            ..body
        };
        self.main_area = Rect {
            height: body.height - status_h,
            ..body
        };
        self.sidebar_area = show_sidebar.then(|| Rect {
            x: if left {
                area.x
            } else {
                area.x + area.width - sw
            },
            width: sw,
            height: if self.narrow {
                area.height - status_h
            } else {
                area.height
            },
            ..area
        });
        if let Some(sb) = self.sidebar_area {
            for (y, row, _) in self.side_layout(sb).rows {
                if let Some(hit) = row.hit() {
                    self.sidebar_hits.push((Rect { y, height: 1, ..sb }, hit));
                }
            }
        }

        // Size every workspace so background agents keep rendering at the
        // latest terminal dimensions. Size messages apply the agreed sizes
        // to the client parsers in order with the raw output.
        let main = self.main_area;
        self.pane_rects.clear();
        for (wi, ws) in self.workspaces.iter().enumerate() {
            let mut rects = vec![];
            if let Some(&id) = self.zoom.get(&ws.id) {
                rects.push((id, main));
            } else {
                ws.root.rects(main, &mut rects);
            }
            let report = ResizeReport {
                ws: ws.id,
                area: main.into(),
                panes: rects
                    .iter()
                    .map(|(id, r)| {
                        let ir = self.pane_body(*r);
                        PaneSize {
                            id: *id,
                            rows: ir.height.max(2),
                            cols: ir.width.max(2),
                        }
                    })
                    .collect(),
            };
            if self.connected && self.rev != 0 && self.reports.get(&ws.id) != Some(&report) {
                (self.send)(ClientMsg::ResizeReport(report.clone()));
                self.reports.insert(ws.id, report);
            }
            if wi == self.active {
                self.pane_rects = rects;
            }
        }
        for p in self.views.values_mut() {
            p.scroll = p.scroll.min(p.parser.screen().scrollback_len());
        }
    }

    /// Project the client's scrollback offset for the draw, then reset it.
    pub fn with_scrollback<T>(&mut self, view: impl FnOnce(&Self) -> T) -> T {
        for p in self.views.values_mut().filter(|p| p.scroll > 0) {
            p.parser.screen_mut().set_scrollback(p.scroll);
        }
        let result = view(self);
        for p in self.views.values_mut().filter(|p| p.scroll > 0) {
            p.parser.screen_mut().set_scrollback(0);
        }
        result
    }

    // ----- events ----------------------------------------------------------

    /// Takes the daemon's messages up to its first state, the welcome among
    /// them. True when nothing is open there.
    pub fn attach_state(&mut self, messages: &Receiver<AppEvent>) -> anyhow::Result<bool> {
        loop {
            match messages.recv()? {
                AppEvent::Server(welcome @ ServerMsg::Welcome { .. }) => {
                    self.handle_message(welcome)
                }
                AppEvent::Server(state @ ServerMsg::State { .. }) => {
                    let empty = matches!(&state, ServerMsg::State { workspaces, .. } if workspaces.is_empty());
                    self.handle_message(state);
                    return Ok(empty);
                }
                _ => anyhow::bail!("expected initial state from the daemon"),
            }
        }
    }

    pub fn handle(&mut self, ev: AppEvent) {
        match ev {
            // Let a layout command finish before routing subsequent keys to a
            // pane. Output and IPC-driven state can still be handled meanwhile.
            AppEvent::Input(e) if self.pending_cmd.is_some() => self.deferred_input.push_back(e),
            AppEvent::Input(e) => self.input(e),
            AppEvent::Server(message) => self.handle_message(message),
            AppEvent::ServerReconnecting => {
                // The status bar shows "reconnecting" until this clears.
                self.connected = false;
                let pending = self.pending_cmd.take().is_some();
                self.deferred_input.clear();
                for view in self.views.values_mut() {
                    view.cancel_snapshot();
                }
                if pending {
                    self.flash("Last command result unknown", true);
                }
            }
            AppEvent::ServerReconnected { same_daemon } => {
                self.connected = true;
                self.rev = 0;
                self.reports.clear();
                if same_daemon {
                    self.flash("Reconnected", false);
                } else {
                    self.views.clear();
                    self.workspaces.clear();
                    self.watchers.clear();
                    self.composer_reset();
                    self.schedules.clear();
                    self.side_sel = None;
                    self.zoom.clear();
                    self.flash("Reconnected to a restarted daemon", true);
                }
            }
            AppEvent::ServerDisconnected { reason } => {
                self.disconnect_reason = reason;
                self.quit = true;
            }
        }
    }

    pub fn handle_message(&mut self, message: ServerMsg) {
        self.handle_server(message);
        self.arm_cards();
    }

    fn handle_server(&mut self, message: ServerMsg) {
        match message {
            ServerMsg::State {
                rev,
                workspaces,
                panes,
                ..
            } if rev > self.rev => {
                let resubscribe = self.rev == 0;
                self.rev = rev;
                self.apply_state(workspaces, panes, resubscribe);
            }
            ServerMsg::State { .. } => {}
            ServerMsg::Output {
                pane,
                offset,
                bytes,
            } => {
                if let Some(p) = self.views.get_mut(&pane)
                    && !p.apply_output(offset, &bytes)
                {
                    (self.send)(ClientMsg::Subscribe {
                        panes: vec![Subscription {
                            id: pane,
                            resume: None,
                        }],
                    });
                }
            }
            ServerMsg::Snapshot {
                pane,
                offset,
                bytes,
            } => {
                if let Some(p) = self.views.get_mut(&pane) {
                    p.apply_snapshot(offset, &bytes);
                }
            }
            ServerMsg::SnapshotBegin {
                pane,
                epoch,
                offset,
                rows,
                cols,
            } => {
                if let Some(p) = self.views.get_mut(&pane) {
                    p.begin_snapshot(Resume { epoch, offset }, rows, cols);
                }
            }
            ServerMsg::Size {
                pane,
                epoch,
                rows,
                cols,
                ..
            } => {
                // Every view follows the PTY size, also when another client
                // owns it. The draw clips or pads it to the local rect.
                if let Some(p) = self.views.get_mut(&pane) {
                    p.resize(epoch, rows, cols);
                }
            }
            ServerMsg::Welcome { env, features, .. } => {
                self.env = env;
                self.features = features;
                // Sent once per connection: follow the watchers and
                // schedules on this one.
                if self.has_feature("watchers") {
                    (self.send)(ClientMsg::WatcherSubscribe);
                }
                if self.has_feature("schedules") {
                    (self.send)(ClientMsg::ScheduleSubscribe);
                }
                // A pasted `@name` is known without opening the popup first.
                self.ask_profiles();
            }
            ServerMsg::AgentEvents {
                pane,
                agent,
                reset,
                events,
            } => self.agent_events(pane, &agent, reset, events),
            ServerMsg::AgentRefused { panes, message } => {
                for p in panes {
                    self.agent_subs.remove(&p);
                    self.agent_refused.insert(p);
                }
                self.flash(message, true);
            }
            ServerMsg::Schedules { schedules } => self.schedules = schedules,
            ServerMsg::Watchers { watchers } => self.watchers = watchers,
            ServerMsg::Error { message } => self.flash(message, true),
            ServerMsg::Ring {
                pane,
                title,
                message,
                ..
            } => self.show_ring(pane, &title, &message),
            ServerMsg::Reply { id, result } => {
                self.composer_reply(id, &result);
                if let Err(error) = result {
                    self.flash(error, true);
                }
                if self.pending_cmd == Some(id) {
                    self.pending_cmd = None;
                    while self.pending_cmd.is_none() && !self.quit {
                        let Some(event) = self.deferred_input.pop_front() else {
                            break;
                        };
                        self.input(event);
                    }
                }
            }
            ServerMsg::Spawned {
                pane,
                activate,
                agent,
            } => {
                if let Some(ws) = self.workspaces.iter().find(|ws| ws.root.contains(pane)) {
                    self.zoom.remove(&ws.id);
                }
                if activate {
                    self.focus_pane(pane);
                }
                self.layout(self.area);
                if agent && let Some(p) = self.views.get(&pane) {
                    let who = p
                        .meta
                        .parent
                        .map(|f| format!(" by pane {f}"))
                        .unwrap_or_default();
                    self.flash(format!("agent '{}' spawned{who}", p.title()), false);
                }
            }
            ServerMsg::Exited { pane, code } => {
                if let Some(p) = self.views.get_mut(&pane) {
                    p.meta.exited = Some(code);
                }
            }
        }
    }

    fn apply_state(
        &mut self,
        mut workspaces: Vec<WorkspaceMeta>,
        panes: Vec<PaneMeta>,
        resubscribe: bool,
    ) {
        // Archived threads (#32) are in no workspace: nothing to draw or follow.
        let panes = panes
            .into_iter()
            .filter(|p| !p.agent.as_ref().is_some_and(|a| a.archived));
        let active = self.ws().map(|ws| ws.id);
        let layout_changed = !self
            .workspaces
            .iter()
            .map(|ws| (ws.id, &ws.root))
            .eq(workspaces.iter().map(|ws| (ws.id, &ws.root)));
        let old_count = self.views.len();
        self.views
            .retain(|id, _| workspaces.iter().any(|ws| ws.root.contains(*id)));
        let closed = self.views.len() < old_count;
        let mut subscriptions = Vec::new();
        for meta in panes {
            match self.views.entry(meta.id) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if resubscribe {
                        subscriptions.push(Subscription {
                            id: meta.id,
                            resume: entry.get().resume(),
                        });
                    }
                    entry.get_mut().apply_meta(meta);
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    subscriptions.push(Subscription {
                        id: meta.id,
                        resume: None,
                    });
                    entry.insert(PaneView::new(meta));
                }
            }
        }
        if !subscriptions.is_empty() {
            (self.send)(ClientMsg::Subscribe {
                panes: subscriptions,
            });
        }
        self.subscribe_agents(resubscribe);
        // Keep local focus through a state message that was already queued
        // when focus moved. Spawned explicitly carries activation from IPC.
        for ws in &mut workspaces {
            if let Some(old) = self.workspaces.iter().find(|old| old.id == ws.id)
                && ws.root.contains(old.focus)
            {
                ws.focus = old.focus;
            }
        }
        self.active = workspaces
            .iter()
            .position(|ws| Some(ws.id) == active)
            .unwrap_or_else(|| self.active.min(workspaces.len().saturating_sub(1)));
        self.workspaces = workspaces;
        self.zoom.retain(|ws, pane| {
            self.workspaces
                .iter()
                .any(|w| w.id == *ws && w.root.contains(*pane))
        });
        self.reports
            .retain(|ws, _| self.workspaces.iter().any(|w| w.id == *ws));
        if closed && !self.workspaces.is_empty() {
            self.on_focus();
        } else if resubscribe {
            // Attaching counts as activity, and the daemon needs this
            // client's focus to accept its ring acknowledgements.
            self.report_focus();
        }
        if layout_changed || resubscribe {
            self.layout(self.area);
        }
    }

    fn show_ring(&mut self, pane: PaneId, title: &str, message: &str) {
        let looking = self.outer_focused && self.focused() == Some(pane);
        let clean = |s: &str| {
            s.chars()
                .filter(|c| !c.is_control() && *c != ';')
                .collect::<String>()
        };
        if !(self.cfg.notify.only_unfocused && looking) {
            let (t, m) = (clean(title), clean(message));
            let seq = match self.cfg.notify.terminal.as_str() {
                "osc9" => format!("\x1b]9;{t}: {m}\x07"),
                "osc777" => format!("\x1b]777;notify;{t};{m}\x07"),
                "osc99" => format!("\x1b]99;;{t}: {m}\x1b\\"),
                "bell" => "\x07".to_string(),
                _ => String::new(),
            };
            if !seq.is_empty() {
                if std::env::var_os("TMUX").is_some() && seq != "\x07" {
                    // tmux passthrough so the notification reaches the real terminal.
                    self.out.extend_from_slice(
                        format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b")).as_bytes(),
                    );
                } else {
                    self.out.extend_from_slice(seq.as_bytes());
                }
            }
        }
    }

    /// Expire UI timers. Returns true if something changed.
    pub fn tick(&mut self) -> bool {
        let mut changed = false;
        if self
            .caption
            .as_ref()
            .is_some_and(|c| !self.prefix_armed && c.2.elapsed() >= Duration::from_millis(2200))
        {
            self.caption = None;
            changed = true;
        }
        if self
            .flash
            .as_ref()
            .is_some_and(|(_, t, _)| t.elapsed() > Duration::from_secs(4))
        {
            self.flash = None;
            changed = true;
        }
        changed
    }

    pub fn animating(&self) -> bool {
        self.caption.is_some()
            || self.views.values().any(|p| {
                p.meta.working
                    || (self.cfg.rings.pulse
                        && p.meta
                            .ring
                            .as_ref()
                            .is_some_and(|r| r.kind == RingKind::Attention))
            })
    }

    fn input(&mut self, ev: Event) {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.key(k),
            Event::Mouse(m) => self.mouse(m),
            Event::Paste(text) => {
                if !matches!(self.overlay, Overlay::None) {
                    if let Overlay::Rename { buf }
                    | Overlay::Settings {
                        edit: Some(buf), ..
                    } = &mut self.overlay
                    {
                        buf.push_str(&text.replace(['\n', '\r'], " "));
                    }
                    return;
                }
                if self.home_open() {
                    self.home_paste(&text);
                    return;
                }
                if let Some(id) = self.focused().filter(|id| self.agent_meta(*id).is_some()) {
                    self.chat_paste(id, &text);
                    return;
                }
                if let Some(p) = self.focused().and_then(|id| self.views.get_mut(&id)) {
                    p.scroll = 0;
                    let bytes = if p.parser.screen().bracketed_paste() {
                        format!("\x1b[200~{text}\x1b[201~").into_bytes()
                    } else {
                        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
                    };
                    (self.send)(ClientMsg::Input {
                        pane: p.meta.id,
                        bytes,
                    });
                }
            }
            Event::FocusGained => {
                self.outer_focused = true;
                self.on_focus();
            }
            Event::FocusLost => {
                self.outer_focused = false;
                self.report_focus();
            }
            _ => {}
        }
    }

    fn show_key(&mut self, keys: Vec<Vec<String>>, label: impl Into<String>) {
        if self.cfg.show_keys {
            self.caption = Some((keys, label.into(), Instant::now()));
        }
    }

    /// What a key does in the open overlay, for the caption. None: don't caption it.
    fn overlay_label(&self, k: &KeyEvent) -> Option<&'static str> {
        use KeyCode::*;
        Some(match (&self.overlay, k.code) {
            (Overlay::Launcher { .. }, Enter) => "start in a new workspace",
            (Overlay::Launcher { .. }, Char('|') | Char('v') | Right) => "start as a split right",
            (Overlay::Launcher { .. }, Char('-') | Char('s') | Char('d')) => {
                "start as a split down"
            }
            (Overlay::Inbox { .. }, Enter) => "jump to it",
            (Overlay::Inbox { .. }, Char('x')) => "dismiss",
            (Overlay::Inbox { .. }, Char('c')) => "clear all",
            (Overlay::Confirm(_), Char('y') | Enter) => "confirm",
            (Overlay::Mode { .. }, Enter) => "set the mode",
            (Overlay::Bypass { .. }, Char('B')) => "turn on Bypass",
            (Overlay::Rename { .. }, Enter) => "rename",
            (Overlay::Rename { .. }, _) => return None,
            (_, Up | Down | Char('j') | Char('k') | Tab | BackTab) => "",
            (_, Esc) => "close",
            _ => return None,
        })
    }

    fn key(&mut self, k: KeyEvent) {
        if !matches!(self.overlay, Overlay::None) {
            if let Some(l) = self.overlay_label(&k) {
                self.show_key(vec![keys::caps(&k)], l);
            }
            self.overlay_key(k);
            return;
        }
        if self.prefix_armed {
            self.prefix_armed = false;
            let pre = keys::spec_caps(&self.cfg.prefix);
            if keys::matches(&self.prefix, &k) {
                self.send_key(&k);
                return;
            }
            if k.code == KeyCode::Esc {
                self.caption = None;
                return;
            }
            if let Some(a) = self
                .prefix_binds
                .iter()
                .find(|(s, _)| keys::matches(s, &k))
                .map(|(_, a)| *a)
            {
                self.show_key(vec![pre, keys::caps(&k)], a.label());
                self.run(a);
            }
            return;
        }
        if self.side_sel.is_some() && !keys::matches(&self.prefix, &k) {
            // A direct binding (another way out) still works.
            if !self.direct_binds.iter().any(|(s, _)| keys::matches(s, &k)) {
                self.sidebar_key(k);
                return;
            }
        }
        if self.scroll_mode && self.scroll_key(&k) {
            return;
        }
        if keys::matches(&self.prefix, &k) {
            self.prefix_armed = true;
            self.show_key(vec![keys::spec_caps(&self.cfg.prefix)], "");
            return;
        }
        if let Some(a) = self
            .direct_binds
            .iter()
            .find(|(s, _)| keys::matches(s, &k))
            .map(|(_, a)| *a)
            // A program in a terminal keeps ctrl+k; the prefix opens the
            // palette there.
            .filter(|a| *a != Action::Palette || !self.typing_into_terminal())
        {
            self.show_key(vec![keys::caps(&k)], a.label());
            self.run(a);
            return;
        }
        if self.home_open() {
            self.home_key(k);
            return;
        }
        if let Some(id) = self.focused().filter(|id| self.agent_meta(*id).is_some()) {
            self.chat_key(id, k);
            return;
        }
        self.send_key(&k);
    }

    /// The keys go to a program in a terminal pane.
    pub fn typing_into_terminal(&self) -> bool {
        self.side_sel.is_none()
            && !self.home_open()
            && self.focused().is_some_and(|id| {
                self.agent_meta(id).is_none()
                    && self.views.get(&id).is_some_and(|p| p.meta.exited.is_none())
            })
    }

    fn send_key(&mut self, k: &KeyEvent) {
        let Some(p) = self.focused().and_then(|id| self.views.get_mut(&id)) else {
            return;
        };
        let bytes = keys::encode_key(k, p.app_cursor());
        if bytes.is_empty() {
            return;
        }
        p.scroll = 0;
        (self.send)(ClientMsg::Input {
            pane: p.meta.id,
            bytes,
        });
    }

    /// Keys while in scroll mode. Returns false to pass the key through.
    fn scroll_key(&mut self, k: &KeyEvent) -> bool {
        let Some(p) = self.focused().and_then(|id| self.views.get_mut(&id)) else {
            return false;
        };
        let page = usize::from(p.meta.size.0);
        let scroll = &mut p.scroll;
        match k.code {
            KeyCode::Up | KeyCode::Char('k') => *scroll += 1,
            KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_sub(1),
            KeyCode::PageUp | KeyCode::Char('b') => *scroll += page,
            KeyCode::PageDown | KeyCode::Char('f') | KeyCode::Char(' ') => {
                *scroll = scroll.saturating_sub(page)
            }
            KeyCode::Char('u') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                *scroll += page / 2
            }
            KeyCode::Char('d') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                *scroll = scroll.saturating_sub(page / 2)
            }
            KeyCode::Char('g') | KeyCode::Home => *scroll = usize::MAX / 2,
            KeyCode::Char('G') | KeyCode::End => *scroll = 0,
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                *scroll = 0;
                self.scroll_mode = false;
            }
            _ => {
                return !keys::matches(&self.prefix, k);
            }
        }
        true
    }

    pub fn run(&mut self, a: Action) {
        match a {
            Action::NewWorkspace => {
                let p = self.cfg.default_preset.clone();
                self.new_workspace(&p);
            }
            Action::Launcher => self.overlay = Overlay::Launcher { sel: 0 },
            Action::SplitRight => {
                let p = self.cfg.default_preset.clone();
                self.split(&p, Split::Horizontal)
            }
            Action::SplitDown => {
                let p = self.cfg.default_preset.clone();
                self.split(&p, Split::Vertical)
            }
            Action::ClosePane => {
                if let Some(id) = self.focused() {
                    let running = self.views.get(&id).is_some_and(|p| p.meta.exited.is_none());
                    if self.cfg.confirm_close && running {
                        self.overlay = Overlay::Confirm(Confirm::ClosePane(id));
                    } else {
                        self.close_pane(id);
                    }
                }
            }
            Action::Focus(d) => {
                if let Some(cur) = self.focused() {
                    let mut rects = vec![];
                    self.workspaces[self.active]
                        .root
                        .rects(self.main_area, &mut rects);
                    if let Some(n) = layout::neighbor(&rects, cur, d) {
                        self.focus_pane(n);
                    }
                }
            }
            Action::Resize(d) => {
                if let Some(cur) = self.focused() {
                    self.command(Command::ResizeSplit { pane: cur, dir: d });
                }
            }
            Action::Zoom => {
                if let Some((ws, pane)) = self.ws().map(|ws| (ws.id, ws.focus))
                    && self.zoom.remove(&ws).is_none()
                {
                    self.zoom.insert(ws, pane);
                }
            }
            Action::NextWorkspace => {
                let n = self.workspaces.len();
                if n > 0 {
                    self.set_active((self.active + 1) % n)
                }
            }
            Action::PrevWorkspace => {
                let n = self.workspaces.len();
                if n > 0 {
                    self.set_active((self.active + n - 1) % n)
                }
            }
            Action::Workspace(i) => self.set_active(i),
            Action::NextAttention => {
                let cur = self.focused();
                match self.rings().into_iter().find(|(_, p)| Some(*p) != cur) {
                    Some((_, p)) => self.focus_pane(p),
                    None => self.flash("no rings", false),
                }
            }
            Action::Inbox => self.overlay = Overlay::Inbox { sel: 0 },
            Action::RenameWorkspace => {
                let buf = self.ws().and_then(|w| w.name.clone()).unwrap_or_default();
                self.overlay = Overlay::Rename { buf };
            }
            Action::Settings => {
                self.overlay = Overlay::Settings {
                    sel: 0,
                    edit: None,
                    dirty: false,
                }
            }
            Action::ScrollMode => self.scroll_mode = !self.scroll_mode,
            Action::ToggleSidebar if self.narrow => {
                self.sidebar_peek = !self.sidebar_peek;
                self.side_sel = None;
                // A peek is for picking something: it takes the keys.
                if self.sidebar_peek {
                    self.focus_sidebar();
                }
                self.layout(self.area);
            }
            Action::ToggleSidebar => {
                self.cfg.sidebar.visible = !self.cfg.sidebar.visible;
                self.side_sel = None;
                self.layout(self.area);
            }
            Action::FocusSidebar => self.focus_sidebar(),
            Action::Palette => {
                let picked = self.palette_items("").first().map(|i| i.pick);
                self.overlay = Overlay::Palette {
                    query: String::new(),
                    sel: 0,
                    picked,
                }
            }
            Action::Help => self.overlay = Overlay::Help { scroll: 0 },
            Action::ModePicker => self.open_mode_picker(),
            Action::ContinueThread => self.continue_thread(),
            Action::Home => self.home_shown = !self.home_shown || self.workspaces.is_empty(),
            Action::Detach => self.quit = true,
            Action::Quit => {
                if self.cfg.confirm_close {
                    self.overlay = Overlay::Confirm(Confirm::Quit);
                } else {
                    self.quit = true;
                }
            }
        }
    }

    fn overlay_key(&mut self, k: KeyEvent) {
        let overlay = std::mem::replace(&mut self.overlay, Overlay::None);
        self.overlay = match overlay {
            Overlay::None => Overlay::None,
            Overlay::Help { scroll } => match k.code {
                KeyCode::Down | KeyCode::Char('j') => Overlay::Help { scroll: scroll + 1 },
                KeyCode::Up | KeyCode::Char('k') => Overlay::Help {
                    scroll: scroll.saturating_sub(1),
                },
                KeyCode::PageDown => Overlay::Help {
                    scroll: scroll + 10,
                },
                KeyCode::PageUp => Overlay::Help {
                    scroll: scroll.saturating_sub(10),
                },
                _ => Overlay::None,
            },
            Overlay::Confirm(c) => {
                if matches!(
                    k.code,
                    KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter
                ) {
                    match c {
                        Confirm::ClosePane(id) => self.close_pane(id),
                        Confirm::Quit => self.quit = true,
                        Confirm::CloseWorkspace(ws) => {
                            self.command(Command::CloseWorkspace {
                                ws,
                                remove_worktree: false,
                                force: false,
                            });
                        }
                    }
                }
                Overlay::None
            }
            Overlay::Rename { mut buf } => match k.code {
                KeyCode::Enter => {
                    let name = buf.trim().to_string();
                    if let Some(ws) = self.ws() {
                        self.command(Command::Rename {
                            ws: ws.id,
                            name: (!name.is_empty()).then_some(name),
                        });
                    }
                    Overlay::None
                }
                KeyCode::Esc => Overlay::None,
                KeyCode::Backspace => {
                    buf.pop();
                    Overlay::Rename { buf }
                }
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                    buf.push(c);
                    Overlay::Rename { buf }
                }
                _ => Overlay::Rename { buf },
            },
            Overlay::Launcher { sel } => {
                let n = self.cfg.presets.len().max(1);
                let target = match k.code {
                    KeyCode::Enter => Some(LaunchTarget::NewWorkspace),
                    KeyCode::Char('|') | KeyCode::Char('v') | KeyCode::Right => {
                        Some(LaunchTarget::SplitRight)
                    }
                    KeyCode::Char('-') | KeyCode::Char('s') | KeyCode::Char('d') => {
                        Some(LaunchTarget::SplitDown)
                    }
                    _ => None,
                };
                if let Some(t) = target {
                    if let Some(name) = self.cfg.presets.get(sel).map(|p| p.name.clone()) {
                        if self.workspaces.is_empty() || t == LaunchTarget::NewWorkspace {
                            self.new_workspace(&name);
                        } else {
                            self.split(
                                &name,
                                if t == LaunchTarget::SplitRight {
                                    Split::Horizontal
                                } else {
                                    Split::Vertical
                                },
                            );
                        }
                    }
                    Overlay::None
                } else {
                    match k.code {
                        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                            Overlay::Launcher { sel: (sel + 1) % n }
                        }
                        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => Overlay::Launcher {
                            sel: (sel + n - 1) % n,
                        },
                        KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                            let i = c as usize - '1' as usize;
                            Overlay::Launcher { sel: i.min(n - 1) }
                        }
                        _ => Overlay::None,
                    }
                }
            }
            Overlay::Inbox { sel } => {
                let rings = self.rings();
                let n = rings.len();
                match k.code {
                    KeyCode::Down | KeyCode::Char('j') if n > 0 => {
                        Overlay::Inbox { sel: (sel + 1) % n }
                    }
                    KeyCode::Up | KeyCode::Char('k') if n > 0 => Overlay::Inbox {
                        sel: (sel + n - 1) % n,
                    },
                    KeyCode::Enter => {
                        if let Some((_, p)) = rings.get(sel) {
                            self.focus_pane(*p);
                        }
                        Overlay::None
                    }
                    KeyCode::Char('c') => {
                        for (_, pane) in rings {
                            (self.send)(ClientMsg::AckRing {
                                pane,
                                dismiss: true,
                            });
                        }
                        Overlay::None
                    }
                    KeyCode::Char('x') | KeyCode::Delete => {
                        if let Some(&(_, pane)) = rings.get(sel) {
                            (self.send)(ClientMsg::AckRing {
                                pane,
                                dismiss: true,
                            });
                        }
                        Overlay::Inbox {
                            sel: sel.min(n.saturating_sub(2)),
                        }
                    }
                    KeyCode::Down | KeyCode::Up | KeyCode::Char('j') | KeyCode::Char('k') => {
                        Overlay::Inbox { sel }
                    }
                    _ => Overlay::None,
                }
            }
            Overlay::Settings { sel, edit, dirty } => self.settings_key(k, sel, edit, dirty),
            Overlay::Mode { target, sel } => self.mode_key(k, target, sel),
            Overlay::Bypass { target } => self.bypass_key(k, target),
            Overlay::Watch { watch, sel } => self.watch_key(k, watch, sel),
            Overlay::Palette { query, sel, picked } => self.palette_key(k, query, sel, picked),
        };
    }

    fn settings_key(
        &mut self,
        k: KeyEvent,
        sel: usize,
        edit: Option<String>,
        dirty: bool,
    ) -> Overlay {
        let items = settings::flat();
        let n = items.len();
        let item = items[sel.min(n - 1)].1;
        if let Some(mut buf) = edit {
            return match k.code {
                KeyCode::Enter => {
                    match settings::set(&mut self.cfg, item.key, &buf) {
                        Ok(()) => self.applied(item.key),
                        Err(e) => self.flash(e, true),
                    }
                    Overlay::Settings {
                        sel,
                        edit: None,
                        dirty: true,
                    }
                }
                KeyCode::Esc => Overlay::Settings {
                    sel,
                    edit: None,
                    dirty,
                },
                KeyCode::Backspace => {
                    buf.pop();
                    Overlay::Settings {
                        sel,
                        edit: Some(buf),
                        dirty,
                    }
                }
                KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => {
                    buf.push(c);
                    Overlay::Settings {
                        sel,
                        edit: Some(buf),
                        dirty,
                    }
                }
                _ => Overlay::Settings {
                    sel,
                    edit: Some(buf),
                    dirty,
                },
            };
        }
        match k.code {
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => Overlay::Settings {
                sel: (sel + 1) % n,
                edit: None,
                dirty,
            },
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => Overlay::Settings {
                sel: (sel + n - 1) % n,
                edit: None,
                dirty,
            },
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Char('h')
            | KeyCode::Char('l')
            | KeyCode::Char(' ')
            | KeyCode::Enter => {
                if matches!(item.kind, settings::Kind::Text) {
                    if matches!(k.code, KeyCode::Enter | KeyCode::Char(' ')) {
                        return Overlay::Settings {
                            sel,
                            edit: Some(settings::get(&self.cfg, item.key)),
                            dirty,
                        };
                    }
                    return Overlay::Settings {
                        sel,
                        edit: None,
                        dirty,
                    };
                }
                let dir = if matches!(k.code, KeyCode::Left | KeyCode::Char('h')) {
                    -1
                } else {
                    1
                };
                match settings::step(&mut self.cfg, item, dir) {
                    Ok(()) => self.applied(item.key),
                    Err(e) => self.flash(e, true),
                }
                Overlay::Settings {
                    sel,
                    edit: None,
                    dirty: true,
                }
            }
            KeyCode::Char('s') | KeyCode::Char('w') => {
                // The presets on disk win: the Providers tab (#76) may have
                // changed them since this client read config.toml.
                if let Ok((disk, None)) = Config::load_from(&crate::config::config_path()) {
                    self.cfg.presets = disk.presets;
                    // So do MCP servers and hidden skills (#84).
                    self.cfg.mcp = disk.mcp;
                    self.cfg.skills = disk.skills;
                }
                match self.cfg.save() {
                    Ok(p) => self.flash(format!("saved {}", shorten_path(&p)), false),
                    Err(e) => self.flash(format!("save failed: {e:#}"), true),
                }
                Overlay::Settings {
                    sel,
                    edit: None,
                    dirty: false,
                }
            }
            KeyCode::Char('e') => {
                self.flash(
                    format!(
                        "config file: {}",
                        shorten_path(&crate::config::config_path())
                    ),
                    false,
                );
                Overlay::Settings {
                    sel,
                    edit: None,
                    dirty,
                }
            }
            _ => {
                if dirty {
                    self.flash(
                        "settings changed for this session, prefix s then s saves them",
                        false,
                    );
                }
                Overlay::None
            }
        }
    }

    /// A setting changed live.
    fn applied(&mut self, key: &str) {
        if key.starts_with("agents.")
            || key.starts_with("rings.")
            || matches!(
                key,
                "default_preset"
                    | "inherit_cwd"
                    | "close_on_clean_exit"
                    | "scrollback"
                    | "notify.command"
            )
        {
            (self.send)(ClientMsg::ConfigSet {
                cfg: Box::new(self.cfg.clone()),
            });
        }
        self.pal = Palette::from(&self.cfg.theme);
        self.rebuild_keys();
        let mut buf = vec![];
        if self.cfg.mouse {
            let _ = crossterm::execute!(buf, crossterm::event::EnableMouseCapture);
        } else {
            let _ = crossterm::execute!(buf, crossterm::event::DisableMouseCapture);
        }
        self.out.extend(buf);
    }

    fn mouse(&mut self, m: MouseEvent) {
        if !self.cfg.mouse || !matches!(self.overlay, Overlay::None) {
            return;
        }
        let (x, y) = (m.column, m.row);
        let contains = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;

        if let MouseEventKind::Down(MouseButton::Left) = m.kind
            && let Some(hit) = self
                .sidebar_hits
                .iter()
                .find(|(r, _)| contains(r))
                .map(|(_, h)| *h)
        {
            self.side_sel = None;
            self.open_hit(hit);
            return;
        }
        if let Some(id) = self
            .pane_rects
            .iter()
            .find(|(_, r)| contains(r))
            .map(|(id, _)| *id)
            .filter(|id| self.agent_meta(*id).is_some())
        {
            // Agent panes: click focuses, the wheel scrolls the chat.
            match m.kind {
                MouseEventKind::Down(_) if self.focused() != Some(id) => self.focus_pane(id),
                MouseEventKind::ScrollUp => self.chats.entry(id).or_default().scroll += 3,
                MouseEventKind::ScrollDown => {
                    let ui = self.chats.entry(id).or_default();
                    ui.scroll = ui.scroll.saturating_sub(3);
                }
                _ => {}
            }
            return;
        }
        let hit = self.pane_rects.iter().find(|(_, r)| contains(r)).copied();
        let Some((id, rect)) = hit else { return };
        let ir = self.pane_body(rect);
        let in_inner = contains(&ir);

        if let MouseEventKind::Down(_) = m.kind
            && self.focused() != Some(id)
        {
            self.focus_pane(id);
        }
        let scroll = self.scroll_offset(id);
        let Some(p) = self.views.get_mut(&id) else {
            return;
        };
        let screen = p.parser.screen();
        let mode = screen.mouse_protocol_mode();
        let wants = |need: vt100::MouseProtocolMode| mode as u8 >= need as u8;
        let forward = in_inner
            && scroll == 0
            && match m.kind {
                MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    mode != vt100::MouseProtocolMode::None
                }
                MouseEventKind::Up(_) => wants(vt100::MouseProtocolMode::PressRelease),
                MouseEventKind::Drag(_) => wants(vt100::MouseProtocolMode::ButtonMotion),
                MouseEventKind::Moved => wants(vt100::MouseProtocolMode::AnyMotion),
                _ => false,
            };
        if forward {
            if let Some(bytes) = keys::encode_mouse_sgr(&m, x - ir.x, y - ir.y) {
                (self.send)(ClientMsg::Input { pane: id, bytes });
            }
            return;
        }
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = m.kind == MouseEventKind::ScrollUp;
                if screen.alternate_screen() {
                    // Full-screen app without mouse mode: wheel = arrow keys.
                    let seq: &[u8] = match (up, screen.application_cursor()) {
                        (true, true) => b"\x1bOA",
                        (true, false) => b"\x1b[A",
                        (false, true) => b"\x1bOB",
                        (false, false) => b"\x1b[B",
                    };
                    (self.send)(ClientMsg::Input {
                        pane: id,
                        bytes: seq.repeat(3),
                    });
                } else if up {
                    p.scroll = scroll + 3;
                } else {
                    p.scroll = scroll.saturating_sub(3);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::Node;
    use crate::proto::AgentState;

    fn workspace(id: WorkspaceId, focus: PaneId, root: Node) -> WorkspaceMeta {
        WorkspaceMeta {
            id,
            focus,
            root,
            name: None,
            worktree: None,
        }
    }

    fn emit_state(app: &mut App, workspaces: Vec<WorkspaceMeta>) {
        let mut ids = vec![];
        for ws in &workspaces {
            ws.root.panes(&mut ids);
        }
        let panes = ids
            .into_iter()
            .map(|id| PaneMeta {
                id,
                title: id.to_string(),
                name: None,
                cwd: None,
                branch: None,
                project: None,
                fg: String::new(),
                ring: None,
                working: false,
                exited: None,
                last_message: None,
                parent: None,
                state: AgentState::Starting,
                size: (12, 24),
                scrollback: 20,
                agent: None,
            })
            .collect();
        app.handle_message(ServerMsg::State {
            rev: app.rev + 1,
            workspaces,
            panes,
            usage: Vec::new(),
            clients: 0,
        });
    }

    #[test]
    fn an_archived_thread_is_neither_viewed_nor_subscribed() {
        let mut app = App::new(Config::default(), |_| {});
        emit_state(&mut app, vec![workspace(1, 1, Node::Leaf(1))]);
        let agent: crate::proto::AgentMeta = serde_json::from_value(serde_json::json!({
            "id": "a", "provider": "claude", "permission_mode": "default", "last_event": 0,
            "busy": false, "running": false, "pending": [], "archived": true
        }))
        .unwrap();
        let mut archived = app.views[&1].meta.clone();
        archived.id = 2;
        archived.agent = Some(agent);
        app.handle_message(ServerMsg::State {
            rev: app.rev + 1,
            workspaces: vec![workspace(1, 1, Node::Leaf(1))],
            panes: vec![app.views[&1].meta.clone(), archived],
            usage: Vec::new(),
            clients: 0,
        });
        assert!(!app.views.contains_key(&2));
    }

    #[test]
    fn closing_a_workspace_keeps_surviving_view_state() {
        let mut app = App::new(Config::default(), |_| {});
        let mut workspaces = (1..=3)
            .map(|id| workspace(id, id, Node::Leaf(id)))
            .collect::<Vec<_>>();
        emit_state(&mut app, workspaces.clone());
        app.run(Action::Zoom);
        app.views.get_mut(&1).unwrap().scroll = 4;
        app.set_active(1);
        app.run(Action::Zoom);
        let pane = app.views.get_mut(&2).unwrap();
        pane.parser.process(&b"line\r\n".repeat(20));
        pane.scroll = 8;
        app.set_active(2);
        app.run(Action::Zoom);

        workspaces.remove(0);
        emit_state(&mut app, workspaces);

        assert_eq!(app.active, 1);
        assert!(app.is_zoomed(3));
        app.set_active(0);
        assert!(app.is_zoomed(2));
        assert_eq!(app.scroll_offset(2), 8);
        assert_eq!(app.scroll_offset(1), 0);
        assert_eq!(app.scroll_offset(3), 0);
    }

    #[test]
    fn views_follow_the_pty_size_not_the_local_rect() {
        let sent = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
        let log = sent.clone();
        let mut app = App::new(Config::default(), move |m| log.borrow_mut().push(m));
        emit_state(&mut app, vec![workspace(1, 1, Node::Leaf(1))]);
        app.layout(Rect::new(0, 0, 80, 24));
        assert!(sent.borrow().iter().any(|m| matches!(
            m,
            ClientMsg::Focus {
                pane: 1,
                window_focused: true
            }
        )));
        app.handle_message(ServerMsg::SnapshotBegin {
            pane: 1,
            epoch: 3,
            offset: 5,
            rows: 48,
            cols: 198,
        });
        app.handle_message(ServerMsg::Snapshot {
            pane: 1,
            offset: 5,
            bytes: b"hello".to_vec(),
        });
        let size = |app: &App| {
            let (rows, cols) = app.views[&1].parser.screen().size();
            (rows.get(), cols.get())
        };
        // Another client owns the PTY: the parser keeps its size.
        app.layout(Rect::new(0, 0, 60, 20));
        assert_eq!(size(&app), (48, 198));
        app.handle_message(ServerMsg::Output {
            pane: 1,
            offset: 11,
            bytes: b" world".to_vec(),
        });
        app.handle_message(ServerMsg::Size {
            pane: 1,
            rows: 22,
            cols: 78,
            epoch: 4,
            owner: Some(9),
        });
        assert_eq!(size(&app), (22, 78));
        assert_eq!(
            app.views[&1].resume(),
            Some(Resume {
                epoch: 4,
                offset: 11
            })
        );
        assert_eq!(app.views[&1].parser.screen().contents(), "hello world");
    }

    #[test]
    fn zoom_clears_when_focus_moves_or_the_zoomed_pane_closes() {
        let mut app = App::new(Config::default(), |_| {});
        let mut root = Node::Leaf(1);
        root.split(1, 2, Split::Horizontal);
        emit_state(&mut app, vec![workspace(1, 1, root)]);
        app.run(Action::Zoom);

        app.focus_pane(1);
        assert!(app.is_zoomed(1));
        app.focus_pane(2);
        assert!(app.zoom.is_empty());

        app.run(Action::Zoom);
        emit_state(&mut app, vec![workspace(1, 1, Node::Leaf(1))]);
        assert!(app.zoom.is_empty());
        assert_eq!(app.focused(), Some(1));
    }
}

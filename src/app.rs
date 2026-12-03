//! TUI state, input handling, layout and terminal notifications.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;

use crate::config::Palette;
use crate::event::AppEvent;
use crate::ipc::Request;
use crate::keys::{self, KeySpec};
use crate::layout::{self, Dir, PaneId, Split, inner};
use crate::server::session::{RingKind, shorten_path};
use crate::server::{RingEvent, Server, ServerEffect, Workspace};
use crate::settings;

/// Agent rows shown under one workspace in the sidebar.
pub const MAX_AGENT_ROWS: usize = 8;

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
    Help,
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
            "help" => Help,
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
            Help => "help".into(),
            Quit => "quit".into(),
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
            "toggle_sidebar" => "toggle sidebar",
            "help" => "this help",
            "quit" => "quit",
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
}

pub struct App {
    pub server: Server,
    pub pal: Palette,
    pub active: usize,
    /// Lines scrolled back from the bottom, per pane.
    scroll_offsets: HashMap<PaneId, usize>,
    /// Zoomed pane, per workspace index.
    zoom: HashMap<usize, PaneId>,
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
    pub sidebar_hits: Vec<(Rect, usize)>,
    /// Bytes for the outer terminal (notifications, mode switches).
    pub out: Vec<u8>,
    pub started: Instant,
}

impl App {
    pub fn new(server: Server) -> App {
        let mut app = App {
            pal: Palette::from(&server.cfg.theme),
            server,
            active: 0,
            scroll_offsets: HashMap::new(),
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
        };
        app.rebuild_keys();
        app
    }

    pub fn rebuild_keys(&mut self) {
        self.prefix = keys::parse_spec(&self.server.cfg.prefix).unwrap_or_else(|| {
            self.flash(
                format!("bad prefix '{}', using ctrl+b", self.server.cfg.prefix),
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
        let mut bad = vec![];
        self.prefix_binds = build(&self.server.cfg.keys.prefix, &mut bad);
        self.direct_binds = build(&self.server.cfg.keys.direct, &mut bad);
        if !bad.is_empty() {
            self.flash(
                format!("unknown keys/actions in config: {}", bad.join(", ")),
                true,
            );
        }
    }

    pub fn flash(&mut self, msg: impl Into<String>, error: bool) {
        self.flash = Some((msg.into(), Instant::now(), error));
    }

    // ----- panes & workspaces -------------------------------------------

    pub fn ws(&self) -> Option<&Workspace> {
        self.server.workspaces.get(self.active)
    }

    pub fn focused(&self) -> Option<PaneId> {
        self.ws().map(|w| w.focus)
    }

    pub fn scroll_offset(&self, id: PaneId) -> usize {
        self.scroll_offsets.get(&id).copied().unwrap_or_default()
    }

    pub fn is_zoomed(&self, id: PaneId) -> bool {
        self.zoom.get(&self.active) == Some(&id)
    }

    fn spawn_preset(
        &mut self,
        preset_name: &str,
        cwd: Option<PathBuf>,
        rows: u16,
        cols: u16,
    ) -> Option<PaneId> {
        match self.server.spawn(preset_name, cwd, rows, cols) {
            Ok(id) => Some(id),
            Err(e) => {
                self.flash(e, true);
                None
            }
        }
    }

    pub fn new_workspace(&mut self, preset: &str) -> bool {
        let cwd = self.server.focused_cwd(self.focused());
        let r = inner(self.main_area);
        let Some(id) = self.spawn_preset(preset, cwd, r.height.max(10), r.width.max(20)) else {
            return false;
        };
        let wi = self.server.add_workspace(id, None, self.main_area);
        self.set_active(wi);
        true
    }

    fn split(&mut self, preset: &str, split: Split) {
        let Some(focus) = self.focused() else { return };
        let cwd = self.server.focused_cwd(Some(focus));
        let rect = self
            .pane_rects
            .iter()
            .find(|(p, _)| *p == focus)
            .map(|(_, r)| inner(*r))
            .unwrap_or(self.main_area);
        let (rows, cols) = match split {
            Split::Horizontal => (rect.height, rect.width / 2),
            Split::Vertical => (rect.height / 2, rect.width),
        };
        let Some(id) = self.spawn_preset(preset, cwd, rows, cols) else {
            return;
        };
        let ws = &mut self.server.workspaces[self.active];
        ws.root.split(focus, id, split);
        ws.focus = id;
        self.zoom.remove(&self.active);
    }

    fn set_active(&mut self, i: usize) {
        if i < self.server.workspaces.len() {
            self.active = i;
            self.scroll_mode = false;
            self.on_focus();
        }
    }

    fn focus_pane(&mut self, id: PaneId) {
        if let Some(wi) = self.server.focus_pane(id) {
            if self.zoom.get(&wi) != Some(&id) {
                self.zoom.remove(&wi);
            }
            self.set_active(wi);
        }
    }

    /// Focus moved: maybe clear the ring of the pane you now look at.
    fn on_focus(&mut self) {
        if !self.server.cfg.rings.clear_on_focus {
            return;
        }
        if let Some(p) = self.focused().and_then(|id| self.server.panes.get_mut(&id)) {
            p.ring = None;
        }
    }

    fn close_pane(&mut self, id: PaneId) {
        let effect = self.server.close_pane(id);
        self.apply_server_effect(effect);
    }

    // ----- layout ----------------------------------------------------------

    pub fn layout(&mut self, area: Rect) {
        self.area = area;
        let status_h = if area.height > 3 { 1 } else { 0 };
        self.status_area = Rect {
            y: area.y + area.height - status_h,
            height: status_h,
            ..area
        };
        let body = Rect {
            height: area.height - status_h,
            ..area
        };
        let sw = self.server.cfg.sidebar.width.min(body.width / 2);
        let show_sidebar = self.server.cfg.sidebar.visible && body.width >= sw + 20;
        if show_sidebar {
            let left = self.server.cfg.sidebar.position != "right";
            let sb = Rect {
                x: if left {
                    body.x
                } else {
                    body.x + body.width - sw
                },
                width: sw,
                ..body
            };
            self.main_area = Rect {
                x: if left { body.x + sw } else { body.x },
                width: body.width - sw,
                ..body
            };
            self.sidebar_area = Some(sb);
            // Hit boxes for clicking workspaces (must match ui::draw_sidebar).
            self.sidebar_hits.clear();
            let mut y = sb.y + 2;
            for i in 0..self.server.workspaces.len() {
                let per = self.ws_block_height(i);
                if y + 1 > sb.y + sb.height {
                    break;
                }
                self.sidebar_hits.push((
                    Rect {
                        x: sb.x,
                        y,
                        width: sb.width,
                        height: per.min(sb.y + sb.height - y),
                    },
                    i,
                ));
                y += per + 1;
            }
        } else {
            self.main_area = body;
            self.sidebar_area = None;
            self.sidebar_hits.clear();
        }

        // Size every pane of every workspace, so background agents render right.
        let main = self.main_area;
        let mut active_rects = vec![];
        for (wi, ws) in self.server.workspaces.iter_mut().enumerate() {
            ws.nominal = main;
            let mut rects = vec![];
            if let Some(&id) = self.zoom.get(&wi) {
                rects.push((id, main));
            } else {
                ws.root.rects(main, &mut rects);
            }
            for (id, r) in &rects {
                if let Some(p) = self.server.panes.get_mut(id) {
                    let ir = inner(*r);
                    p.resize(ir.height, ir.width);
                }
            }
            if wi == self.active {
                active_rects = rects;
            }
        }
        self.pane_rects = active_rects;
        self.scroll_offsets.retain(|id, offset| {
            let Some(p) = self.server.panes.get(id) else {
                return false;
            };
            *offset = (*offset).min(p.parser.screen().scrollback_len());
            *offset > 0
        });
    }

    /// Project the client viewport onto the shared parser for a draw or legacy
    /// screen read, then return the parser to the live screen.
    pub fn with_scrollback<T>(&mut self, view: impl FnOnce(&mut Self) -> T) -> T {
        for (&id, &offset) in &self.scroll_offsets {
            if let Some(p) = self.server.panes.get_mut(&id) {
                p.parser.screen_mut().set_scrollback(offset);
            }
        }
        let result = view(self);
        for id in self.scroll_offsets.keys() {
            if let Some(p) = self.server.panes.get_mut(id) {
                p.parser.screen_mut().set_scrollback(0);
            }
        }
        result
    }

    fn sidebar_block_height(&self) -> u16 {
        let sb = &self.server.cfg.sidebar;
        1 + u16::from(sb.show_cwd || sb.show_branch) + u16::from(sb.show_message)
    }

    /// Sidebar rows for workspace i: its block plus one row per agent (capped).
    pub fn ws_block_height(&self, i: usize) -> u16 {
        self.sidebar_block_height() + self.server.ws_agents(i).len().min(MAX_AGENT_ROWS) as u16
    }

    // ----- events ----------------------------------------------------------

    pub fn handle(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::Input(e) => self.input(e),
            AppEvent::Output(id, bytes) => {
                if let Some(ring) = self.server.output(id, &bytes) {
                    self.show_ring(ring);
                }
            }
            AppEvent::Exited(id) => {
                let effect = self.server.exited(id);
                self.apply_server_effect(effect);
            }
            AppEvent::Request(req, reply) => {
                let (response, effect) = if matches!(req, Request::Read { .. }) {
                    self.with_scrollback(|app| app.server.request(req, app.active))
                } else {
                    self.server.request(req, self.active)
                };
                self.apply_server_effect(effect);
                let _ = reply.send(response);
            }
        }
    }

    fn apply_server_effect(&mut self, effect: Option<ServerEffect>) {
        match effect {
            Some(ServerEffect::Ring(ring)) => self.show_ring(ring),
            Some(ServerEffect::Closed {
                pane,
                removed_workspace,
            }) => {
                self.scroll_offsets.remove(&pane);
                self.zoom.retain(|_, zoomed| *zoomed != pane);
                if let Some(wi) = removed_workspace {
                    let count = self.server.workspaces.len();
                    for i in wi..count {
                        if let Some(zoomed) = self.zoom.remove(&(i + 1)) {
                            self.zoom.insert(i, zoomed);
                        }
                    }
                    if self.active > wi || self.active >= count {
                        self.active = self.active.saturating_sub(1);
                    }
                }
                if self.server.workspaces.is_empty() {
                    self.quit = true;
                } else {
                    self.on_focus();
                }
            }
            Some(ServerEffect::AgentSpawned {
                pane,
                workspace,
                activate,
            }) => {
                self.zoom.remove(&workspace);
                if activate {
                    self.set_active(workspace);
                }
                let p = &self.server.panes[&pane];
                let who = p
                    .parent
                    .map(|f| format!(" by pane {f}"))
                    .unwrap_or_default();
                self.flash(format!("agent '{}' spawned{who}", p.title()), false);
            }
            None => {}
        }
    }

    fn show_ring(&mut self, ring: RingEvent) {
        let looking = self.outer_focused && self.focused() == Some(ring.pane);
        let clean = |s: &str| {
            s.chars()
                .filter(|c| !c.is_control() && *c != ';')
                .collect::<String>()
        };
        if !(self.server.cfg.notify.only_unfocused && looking) {
            let (t, m) = (clean(&ring.title), clean(&ring.message));
            let seq = match self.server.cfg.notify.terminal.as_str() {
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

    /// Update server state and expire UI timers. Returns true if something changed.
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
        let (server_changed, rings) = self.server.tick();
        changed |= server_changed;
        for ring in rings {
            self.show_ring(ring);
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
            || self.server.panes.values().any(|p| {
                p.working
                    || (self.server.cfg.rings.pulse
                        && p.ring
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
                if let Some(p) = self.focused().and_then(|id| self.server.panes.get_mut(&id)) {
                    self.scroll_offsets.remove(&p.id);
                    if p.parser.screen().bracketed_paste() {
                        p.write(b"\x1b[200~");
                        p.write(text.as_bytes());
                        p.write(b"\x1b[201~");
                    } else {
                        p.write(text.replace("\r\n", "\r").replace('\n', "\r").as_bytes());
                    }
                }
            }
            Event::FocusGained => {
                self.outer_focused = true;
                self.on_focus();
            }
            Event::FocusLost => self.outer_focused = false,
            _ => {}
        }
    }

    fn show_key(&mut self, keys: Vec<Vec<String>>, label: impl Into<String>) {
        if self.server.cfg.show_keys {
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
            let pre = keys::spec_caps(&self.server.cfg.prefix);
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
        if self.scroll_mode && self.scroll_key(&k) {
            return;
        }
        if keys::matches(&self.prefix, &k) {
            self.prefix_armed = true;
            self.show_key(vec![keys::spec_caps(&self.server.cfg.prefix)], "");
            return;
        }
        if let Some(a) = self
            .direct_binds
            .iter()
            .find(|(s, _)| keys::matches(s, &k))
            .map(|(_, a)| *a)
        {
            self.show_key(vec![keys::caps(&k)], a.label());
            self.run(a);
            return;
        }
        self.send_key(&k);
    }

    fn send_key(&mut self, k: &KeyEvent) {
        let Some(p) = self.focused().and_then(|id| self.server.panes.get_mut(&id)) else {
            return;
        };
        let bytes = keys::encode_key(k, p.app_cursor());
        if bytes.is_empty() {
            return;
        }
        self.scroll_offsets.remove(&p.id);
        p.ring = None;
        if k.code == KeyCode::Enter && p.exited.is_none() {
            p.idle_armed = true;
        }
        p.write(&bytes);
    }

    /// Keys while in scroll mode. Returns false to pass the key through.
    fn scroll_key(&mut self, k: &KeyEvent) -> bool {
        let Some(p) = self.focused().and_then(|id| self.server.panes.get(&id)) else {
            return false;
        };
        let page = p.size.0 as usize;
        let scroll = self.scroll_offsets.entry(p.id).or_default();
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
                let p = self.server.cfg.default_preset.clone();
                self.new_workspace(&p);
            }
            Action::Launcher => self.overlay = Overlay::Launcher { sel: 0 },
            Action::SplitRight => {
                let p = self.server.cfg.default_preset.clone();
                self.split(&p, Split::Horizontal)
            }
            Action::SplitDown => {
                let p = self.server.cfg.default_preset.clone();
                self.split(&p, Split::Vertical)
            }
            Action::ClosePane => {
                if let Some(id) = self.focused() {
                    let running = self
                        .server
                        .panes
                        .get(&id)
                        .is_some_and(|p| p.exited.is_none());
                    if self.server.cfg.confirm_close && running {
                        self.overlay = Overlay::Confirm(Confirm::ClosePane(id));
                    } else {
                        self.close_pane(id);
                    }
                }
            }
            Action::Focus(d) => {
                if let Some(cur) = self.focused() {
                    let mut rects = vec![];
                    self.server.workspaces[self.active]
                        .root
                        .rects(self.main_area, &mut rects);
                    if let Some(n) = layout::neighbor(&rects, cur, d) {
                        self.focus_pane(n);
                    }
                }
            }
            Action::Resize(d) => {
                if let Some(cur) = self.focused() {
                    self.server.workspaces[self.active]
                        .root
                        .resize(cur, d, 0.05);
                }
            }
            Action::Zoom => {
                if let Some(id) = self.focused()
                    && self.zoom.remove(&self.active).is_none()
                {
                    self.zoom.insert(self.active, id);
                }
            }
            Action::NextWorkspace => {
                let n = self.server.workspaces.len();
                if n > 0 {
                    self.set_active((self.active + 1) % n)
                }
            }
            Action::PrevWorkspace => {
                let n = self.server.workspaces.len();
                if n > 0 {
                    self.set_active((self.active + n - 1) % n)
                }
            }
            Action::Workspace(i) => self.set_active(i),
            Action::NextAttention => {
                let cur = self.focused();
                match self
                    .server
                    .rings()
                    .into_iter()
                    .find(|(_, p)| Some(*p) != cur)
                {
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
            Action::ToggleSidebar => {
                self.server.cfg.sidebar.visible = !self.server.cfg.sidebar.visible
            }
            Action::Help => self.overlay = Overlay::Help { scroll: 0 },
            Action::Quit => {
                if self.server.cfg.confirm_close {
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
                    }
                }
                Overlay::None
            }
            Overlay::Rename { mut buf } => match k.code {
                KeyCode::Enter => {
                    let name = buf.trim().to_string();
                    if let Some(ws) = self.server.workspaces.get_mut(self.active) {
                        ws.name = (!name.is_empty()).then_some(name);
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
                let n = self.server.cfg.presets.len().max(1);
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
                    if let Some(name) = self.server.cfg.presets.get(sel).map(|p| p.name.clone()) {
                        if self.server.workspaces.is_empty() || t == LaunchTarget::NewWorkspace {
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
                let rings = self.server.rings();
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
                        for p in self.server.panes.values_mut() {
                            p.ring = None;
                        }
                        Overlay::None
                    }
                    KeyCode::Char('x') | KeyCode::Delete => {
                        if let Some((_, p)) = rings.get(sel)
                            && let Some(p) = self.server.panes.get_mut(p)
                        {
                            p.ring = None;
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
                    match settings::set(&mut self.server.cfg, item.key, &buf) {
                        Ok(()) => self.applied(),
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
                            edit: Some(settings::get(&self.server.cfg, item.key)),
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
                match settings::step(&mut self.server.cfg, item, dir) {
                    Ok(()) => self.applied(),
                    Err(e) => self.flash(e, true),
                }
                Overlay::Settings {
                    sel,
                    edit: None,
                    dirty: true,
                }
            }
            KeyCode::Char('s') | KeyCode::Char('w') => {
                match self.server.cfg.save() {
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
    fn applied(&mut self) {
        let mouse_before = self.server.cfg.mouse;
        self.pal = Palette::from(&self.server.cfg.theme);
        self.rebuild_keys();
        let _ = mouse_before;
        let mut buf = vec![];
        if self.server.cfg.mouse {
            let _ = crossterm::execute!(buf, crossterm::event::EnableMouseCapture);
        } else {
            let _ = crossterm::execute!(buf, crossterm::event::DisableMouseCapture);
        }
        self.out.extend(buf);
    }

    fn mouse(&mut self, m: MouseEvent) {
        if !self.server.cfg.mouse || !matches!(self.overlay, Overlay::None) {
            return;
        }
        let (x, y) = (m.column, m.row);
        let contains = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;

        if let MouseEventKind::Down(MouseButton::Left) = m.kind
            && let Some(i) = self
                .sidebar_hits
                .iter()
                .find(|(r, _)| contains(r))
                .map(|(_, i)| *i)
        {
            self.set_active(i);
            return;
        }
        let hit = self.pane_rects.iter().find(|(_, r)| contains(r)).copied();
        let Some((id, rect)) = hit else { return };
        let ir = inner(rect);
        let in_inner = contains(&ir);

        if let MouseEventKind::Down(_) = m.kind
            && self.focused() != Some(id)
        {
            self.focus_pane(id);
        }
        let scroll = self.scroll_offset(id);
        let Some(p) = self.server.panes.get_mut(&id) else {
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
                p.write(&bytes);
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
                    for _ in 0..3 {
                        p.write(seq);
                    }
                } else if up {
                    self.scroll_offsets.insert(id, scroll + 3);
                } else {
                    self.scroll_offsets.insert(id, scroll.saturating_sub(3));
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn app_with_workspaces(panes: &[PaneId]) -> App {
        let (tx, _) = std::sync::mpsc::channel();
        let mut server = Server::new(Config::default(), tx, PathBuf::new(), None);
        for &id in panes {
            server.add_workspace(id, None, Rect::default());
        }
        App::new(server)
    }

    #[test]
    fn closing_a_workspace_keeps_surviving_view_state() {
        let mut app = app_with_workspaces(&[1, 2, 3]);
        app.run(Action::Zoom);
        app.scroll_offsets.insert(1, 4);
        app.set_active(1);
        app.run(Action::Zoom);
        app.scroll_offsets.insert(2, 8);
        app.set_active(2);
        app.run(Action::Zoom);

        app.close_pane(1);

        assert_eq!(app.active, 1);
        assert!(app.is_zoomed(3));
        app.set_active(0);
        assert!(app.is_zoomed(2));
        assert_eq!(app.scroll_offset(2), 8);
        assert_eq!(app.scroll_offset(1), 0);
        assert_eq!(app.scroll_offset(3), 0);
    }

    #[test]
    fn zoom_clears_when_focus_moves_or_the_zoomed_pane_closes() {
        let mut app = app_with_workspaces(&[1]);
        app.server.workspaces[0].root.split(1, 2, Split::Horizontal);
        app.run(Action::Zoom);

        app.focus_pane(1);
        assert!(app.is_zoomed(1));
        app.focus_pane(2);
        assert!(app.zoom.is_empty());

        app.run(Action::Zoom);
        app.close_pane(2);
        assert!(app.zoom.is_empty());
        assert_eq!(app.focused(), Some(1));
    }
}

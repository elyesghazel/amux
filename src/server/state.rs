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
    Subscription, WorkspaceId, WorkspaceMeta,
};
use crate::transport;

use super::claude::{self, ClaudeFiles};
use super::client::Client;
use super::session::{Session, SpawnSpec};
use super::{ClientId, ServerEvent};

const DEFAULT_NOMINAL: Rect = Rect::new(0, 0, 160, 48);
const OUTPUT_FRAME_BYTES: usize = 64 * 1024;

pub(super) struct Workspace {
    id: WorkspaceId,
    pub name: Option<String>,
    pub root: Node,
    /// Last focused pane, used for workspace metadata and request defaults.
    pub focus: PaneId,
    /// Last outer area reported by the client, used for agent placement.
    pub nominal: Rect,
}

pub(super) struct Server {
    pub(super) cfg: Config,
    pub(super) panes: HashMap<PaneId, Session>,
    pub(super) workspaces: Vec<Workspace>,
    focused: Option<PaneId>,
    claude: ClaudeFiles,
    next_pane: PaneId,
    events: SyncSender<ServerEvent>,
    clients: HashMap<ClientId, Client>,
    pending_output: HashMap<PaneId, Vec<u8>>,
    socket: PathBuf,
    env: String,
    instance: String,
    last_info: Instant,
    rev: u64,
}

impl Server {
    pub fn new(
        cfg: Config,
        events: SyncSender<ServerEvent>,
        socket: PathBuf,
        env: String,
        claude: ClaudeFiles,
    ) -> Self {
        Self {
            cfg,
            panes: HashMap::new(),
            workspaces: Vec::new(),
            claude,
            next_pane: 1,
            events,
            clients: HashMap::new(),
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
        }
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

    pub fn ack_ring(&mut self, pane: PaneId) {
        if self
            .panes
            .get_mut(&pane)
            .and_then(|p| p.ring.take())
            .is_some()
        {
            self.publish_state();
        }
    }

    pub fn input(&mut self, pane: PaneId, bytes: &[u8]) {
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

    pub fn resize(&mut self, report: ResizeReport) {
        let Some(wi) = self.workspaces.iter().position(|ws| ws.id == report.ws) else {
            return;
        };
        self.workspaces[wi].nominal = report.area.into();
        let mut changed = false;
        for size in report.panes {
            if self.workspaces[wi].root.contains(size.id)
                && let Some(p) = self.panes.get_mut(&size.id)
                && p.resize(size.rows, size.cols)
            {
                let (rows, cols) = p.size;
                let epoch = p.epoch;
                let now = Instant::now();
                // Queue the resize at the same byte boundary that the server
                // parser used, including bytes still awaiting coalescing.
                self.flush_pane(size.id, now);
                self.stream(
                    size.id,
                    &ServerMsg::Size {
                        pane: size.id,
                        rows,
                        cols,
                        epoch,
                    },
                    now,
                );
                changed = true;
            }
        }
        if changed {
            self.publish_state();
        }
    }

    pub fn command(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::NewWorkspace {
                preset,
                cwd_from,
                area,
                if_empty,
                cwd,
                argv,
            } => {
                if if_empty && !self.workspaces.is_empty() {
                    return Ok(());
                }
                let area = Rect::from(area);
                let r = inner(area);
                let cwd = cwd.or_else(|| self.focused_cwd(cwd_from));
                let rows = r.height.max(10);
                let cols = r.width.max(20);
                let pane = if let Some(argv) = argv {
                    let custom = Preset {
                        name: preset,
                        command: argv,
                        claude_hooks: false,
                        env: Default::default(),
                    };
                    self.spawn_preset(custom, cwd, rows, cols, None, None, None)?
                } else {
                    self.spawn(&preset, cwd, rows, cols)?
                };
                let wi = self.add_workspace(pane, None, area);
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
                let cwd = self.focused_cwd(Some(pane));
                let id = self.spawn(&preset, cwd, rows, cols)?;
                self.workspaces[wi].root.split(pane, id, split);
                self.spawned(id, wi, true, false);
            }
            Command::Close { pane } => self.close_pane(pane),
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
        }
        Ok(())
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
        self.send_to(
            id,
            ServerMsg::Welcome {
                proto: PROTOCOL_VERSION,
                version: env!("CARGO_PKG_VERSION").into(),
                env: self.env.clone(),
                client_id: id,
                instance: self.instance.clone(),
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
    }

    pub fn has_client(&self, id: ClientId) -> bool {
        self.clients.contains_key(&id)
    }

    pub fn should_exit(&self) -> bool {
        self.cfg.server.exit_when_empty && self.next_pane > 1 && self.panes.is_empty()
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

    fn state_message(&self) -> ServerMsg {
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
                })
                .collect(),
            panes: self.panes.values().map(Session::meta).collect(),
        }
    }

    pub fn update_config(&mut self, cfg: Config) {
        self.cfg.agents = cfg.agents;
        self.cfg.rings = cfg.rings;
        self.cfg.presets = cfg.presets;
        self.cfg.default_preset = cfg.default_preset;
        self.cfg.scrollback = cfg.scrollback;
        self.cfg.close_on_clean_exit = cfg.close_on_clean_exit;
        self.cfg.notify.command = cfg.notify.command;
        self.cfg.inherit_cwd = cfg.inherit_cwd;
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
        self.next_pane += 1;
        self.panes.insert(id, p);
        Ok(id)
    }

    pub fn close_pane(&mut self, id: PaneId) {
        let Some(wi) = self.ws_of(id) else { return };
        self.pending_output.remove(&id);
        for client in self.clients.values_mut() {
            client.unsubscribe(id);
        }
        if let Some(mut p) = self.panes.remove(&id) {
            p.kill();
        }
        let ws = self.workspaces.remove(wi);
        if let Some(root) = ws.root.remove(id) {
            let focus = if ws.focus == id {
                let mut ids = vec![];
                root.panes(&mut ids);
                ids[0]
            } else {
                ws.focus
            };
            self.workspaces.insert(wi, Workspace { root, focus, ..ws });
        }
        if self.focused == Some(id) {
            let next = wi.min(self.workspaces.len().saturating_sub(1));
            self.focused = self.workspaces.get(next).map(|w| w.focus);
        }
        self.publish_state();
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
        self.clients.retain(|_, client| !client.timed_out(now));
        for (pane, bytes) in std::mem::take(&mut self.pending_output) {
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
        for client in self.clients.values_mut() {
            client.expire(now);
            for (&pane, session) in &mut self.panes {
                if !client.can_recover() {
                    break;
                }
                let Some(resume) = client.pending(pane) else {
                    continue;
                };
                if let Some(bytes) = resume.and_then(|resume| session.replay(resume)) {
                    client.replay(pane, bytes, session.offset);
                } else if let Some((begin, body)) = session.snapshot() {
                    client.snapshot(pane, &begin, &body);
                }
            }
            client.dispatch();
        }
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
        if msg.reply.is_some() {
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
    fn fire(&mut self, id: PaneId) {
        let Some(wi) = self.ws_of(id) else { return };
        let Some(ring) = self.panes.get(&id).and_then(|p| p.ring.as_ref()) else {
            return;
        };
        let workspace = self.ws_name(wi);
        let title = format!("perch · {workspace}");
        let message = ring.message.clone();
        let cmd = self.cfg.notify.command.trim();
        if !cmd.is_empty() {
            let kind = match ring.kind {
                RingKind::Attention => "attention",
                RingKind::Done => "done",
            };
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
        self.send(ServerMsg::Ring {
            pane: id,
            kind: ring.kind,
            title,
            message,
        });
    }

    /// Refresh process info and detect agents that have gone idle.
    pub fn tick(&mut self) {
        let mut changed = false;
        if self.last_info.elapsed() >= Duration::from_secs(1) {
            self.last_info = Instant::now();
            for p in self.panes.values_mut() {
                p.refresh_info();
            }
            changed = true;
        }
        let idle = Duration::from_secs(self.cfg.rings.idle_secs.max(1));
        let mut went_idle = vec![];
        for (id, p) in self.panes.iter_mut() {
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

fn run_notification(mut command: ProcessCommand, timeout: Duration) -> io::Result<ExitStatus> {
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
    let mut child = command.spawn()?;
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
    use std::os::unix::process::ExitStatusExt;

    use super::*;

    #[test]
    fn notify_command_kills_and_reaps_timed_out_child() {
        let mut command = ProcessCommand::new("sleep");
        command.arg("2");
        let status = run_notification(command, Duration::from_millis(50)).unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
    }
}

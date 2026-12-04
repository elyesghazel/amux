//! One pane: a PTY, the process in it and the vt100 screen it draws on.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::SyncSender;
use std::time::{Instant, SystemTime};

use anyhow::{Context, Result};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::proto::{AgentState, PaneMeta, PaneToken, Resume, Ring, RingKind, ServerMsg};

use super::ServerEvent;
use super::agent::AgentPane;
use crate::layout::PaneId;

const REPLAY_BYTES: usize = 1024 * 1024;

/// Collects what the vt100 parser reports while processing output.
#[derive(Default)]
pub struct Callbacks {
    pub bell: bool,
    pub title: Option<String>,
    pub cwd: Option<PathBuf>,
    synchronized: bool,
    /// (title, body) from OSC 9 / 99 / 777
    pub notes: Vec<(String, String)>,
}

fn s(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim().to_string()
}

fn join(parts: &[&[u8]]) -> String {
    parts.iter().map(|p| s(p)).collect::<Vec<_>>().join(";")
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&input[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl vt100::Callbacks for Callbacks {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bell = true;
    }

    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(s(title));
    }

    fn unhandled_csi(
        &mut self,
        _: &mut vt100::Screen,
        first: Option<u8>,
        second: Option<u8>,
        params: &[&[u16]],
        action: char,
    ) {
        // vt100's escape parser handles sequences split across PTY reads and
        // distinguishes DEC mode changes from bytes inside control strings.
        if first == Some(b'?')
            && second.is_none()
            && matches!(action, 'h' | 'l')
            && params.contains(&&[2026][..])
        {
            self.synchronized = action == 'h';
        }
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        match params {
            // OSC 9;4;... is ConEmu progress, not a notification.
            [b"9", b"4", ..] => {}
            [b"9", rest @ ..] if !rest.is_empty() => self.notes.push((String::new(), join(rest))),
            [b"777", b"notify", title, body @ ..] => self.notes.push((s(title), join(body))),
            [b"99", .., payload] => self.notes.push((String::new(), s(payload))),
            [b"7", url] => {
                let url = s(url);
                if let Some(rest) = url.strip_prefix("file://")
                    && let Some(i) = rest.find('/')
                {
                    self.cwd = Some(PathBuf::from(percent_decode(&rest[i..])));
                }
            }
            _ => {}
        }
    }
}

pub struct Session {
    id: PaneId,
    scrollback: usize,
    pub parser: vt100::Parser<Callbacks>,
    pub offset: u64,
    pub epoch: u32,
    replay: VecDeque<u8>,
    epoch_base: Option<Vec<u8>>,
    pty: Option<Pty>,
    /// Set for a structured agent pane. Its screen is a text rendering of
    /// the agent's events, written by the daemon instead of a PTY.
    pub agent: Option<Box<AgentPane>>,
    pub size: (u16, u16),
    pub preset: String,
    pub osc_title: Option<String>,
    pub cwd: Option<PathBuf>,
    pub branch: Option<String>,
    /// Git repository root, the main one for a linked worktree.
    pub project: Option<PathBuf>,
    /// Name of the foreground process (claude, vim, fish, ...)
    pub fg: String,
    pub ring: Option<Ring>,
    /// Agent is busy (from hooks or from output while armed).
    pub working: bool,
    pub last_output: Option<Instant>,
    /// Got at least one hook message: trust hooks, skip heuristics.
    pub hooked: bool,
    /// You sent Enter since the last ring, so going quiet means "your turn".
    pub idle_armed: bool,
    pub exited: Option<u32>,
    pub last_message: Option<String>,
    /// Name given by whoever spawned it ("tests", "docs").
    pub label: Option<String>,
    /// The pane whose agent spawned this one.
    pub parent: Option<PaneId>,
    pub state: AgentState,
    /// Final message of the agent's last turn (from the Stop hook transcript).
    pub reply: Option<String>,
    /// This pane's PERCH_PANE_TOKEN. In memory only, gone with the pane.
    pub token: PaneToken,
    /// This pane's port preview capability (#47), also in its environment
    /// as `PERCH_PREVIEW_BASE`. In memory only, gone with the pane.
    pub preview: Option<PaneToken>,
    /// Holds this worktree's development port allocation while the pane exists.
    pub(super) worktree_env: Option<std::sync::Arc<super::worktree_env::WorktreeEnvironment>>,
}

struct Pty {
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

pub struct SpawnSpec<'a> {
    pub command: &'a [String],
    pub cwd: Option<&'a Path>,
    pub env: Vec<(String, String)>,
}

impl Session {
    pub fn spawn(
        id: PaneId,
        preset: &str,
        spec: SpawnSpec,
        rows: u16,
        cols: u16,
        scrollback: usize,
        tx: SyncSender<ServerEvent>,
    ) -> Result<Self> {
        let (rows, cols) = (rows.max(2), cols.max(2));
        let pty = native_pty_system();
        let pair = pty
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty")?;

        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let mut cmd = match spec.command.split_first() {
            Some((prog, args)) => {
                let mut c = CommandBuilder::new(prog);
                c.args(args);
                c
            }
            None => CommandBuilder::new(&shell),
        };
        if let Some(cwd) = spec.cwd.filter(|p| p.is_dir()) {
            cmd.cwd(cwd);
        } else if let Ok(home) = std::env::var("HOME") {
            cmd.cwd(home);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "perch");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        cmd.env("PERCH_PANE", id.to_string());
        for var in crate::compat::env_names("PARENT") {
            cmd.env_remove(var);
        }
        for (k, v) in spec.env {
            cmd.env(k, v);
        }
        // Set last, so neither an inherited value nor a preset's env can pick it.
        let token = PaneToken::generate().context("pane token")?;
        for var in crate::compat::env_names("PANE_TOKEN") {
            cmd.env_remove(var);
        }
        cmd.env("PERCH_PANE_TOKEN", token.expose());

        // A session leader: the orphan reaper must leave it to `reap`.
        let child = super::reaper::own(|| pair.slave.spawn_command(cmd), |c| c.process_id())
            .with_context(|| format!("starting {:?}", spec.command))?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;

        std::thread::spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(ServerEvent::Output(id, buf[..n].to_vec())).is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = tx.send(ServerEvent::Exited(id));
        });

        let mut session = Self::blank(id, preset, spec.cwd, rows, cols, scrollback, token);
        session.pty = Some(Pty {
            writer,
            master: pair.master,
            child,
        });
        Ok(session)
    }

    /// A structured agent pane: no PTY, the daemon writes its screen.
    pub fn agent(
        id: PaneId,
        preset: &str,
        agent: AgentPane,
        rows: u16,
        cols: u16,
        scrollback: usize,
        token: PaneToken,
    ) -> Self {
        let cwd = agent.spec.cwd.clone();
        let mut session = Self::blank(
            id,
            preset,
            cwd.as_deref(),
            rows.max(2),
            cols.max(2),
            scrollback,
            token,
        );
        session.fg = agent.spec.provider.clone();
        session.hooked = true;
        session.agent = Some(Box::new(agent));
        session
    }

    fn blank(
        id: PaneId,
        preset: &str,
        cwd: Option<&Path>,
        rows: u16,
        cols: u16,
        scrollback: usize,
        token: PaneToken,
    ) -> Self {
        let parser = vt100::Parser::new_with_callbacks(
            rows.try_into().unwrap(),
            cols.try_into().unwrap(),
            scrollback,
            Callbacks::default(),
        );
        Self {
            id,
            scrollback,
            parser,
            offset: 0,
            epoch: 0,
            replay: VecDeque::new(),
            epoch_base: Some(Vec::new()),
            pty: None,
            agent: None,
            size: (rows, cols),
            preset: preset.to_string(),
            osc_title: None,
            cwd: cwd.map(Path::to_path_buf),
            branch: None,
            project: None,
            worktree_env: None,
            fg: String::new(),
            ring: None,
            working: false,
            last_output: None,
            hooked: false,
            idle_armed: false,
            exited: None,
            last_message: None,
            label: None,
            parent: None,
            state: AgentState::Starting,
            reply: None,
            token,
            preview: None,
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        if self.exited.is_some() {
            return;
        }
        if let Some(pty) = &mut self.pty {
            let _ = pty.writer.write_all(bytes);
            let _ = pty.writer.flush();
        }
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> bool {
        let (rows, cols) = (rows.max(2), cols.max(2));
        if (rows, cols) == self.size {
            return false;
        }
        if self.exited.is_none()
            && let Some(pty) = &self.pty
            && pty
                .master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .is_err()
        {
            return false;
        }
        self.size = (rows, cols);
        self.parser
            .set_size(rows.try_into().unwrap(), cols.try_into().unwrap());
        self.epoch = self.epoch.wrapping_add(1);
        self.replay.clear();
        self.epoch_base = if self.parser.callbacks().synchronized {
            None
        } else {
            let base = self.format_screen();
            (base.len() <= REPLAY_BYTES).then_some(base)
        };
        true
    }

    /// Feed output into the screen. Returns notifications and whether the title or directory changed.
    pub fn process(&mut self, bytes: &[u8]) -> (bool, Vec<(String, String)>, bool) {
        self.parser.process(bytes);
        self.offset += bytes.len() as u64;
        if self.replay.capacity() == 0 {
            self.replay = VecDeque::with_capacity(REPLAY_BYTES);
        }
        let bytes = if bytes.len() > REPLAY_BYTES {
            self.epoch_base = None;
            &bytes[bytes.len() - REPLAY_BYTES..]
        } else {
            bytes
        };
        let overflow = (self.replay.len() + bytes.len()).saturating_sub(REPLAY_BYTES);
        if overflow != 0 {
            self.epoch_base = None;
            self.replay.drain(..overflow);
        }
        self.replay.extend(bytes);
        self.last_output = Some(Instant::now());
        let cb = self.parser.callbacks_mut();
        let bell = std::mem::take(&mut cb.bell);
        let notes = std::mem::take(&mut cb.notes);
        let mut changed = false;
        if let Some(t) = cb.title.take() {
            changed |= self.osc_title.as_ref() != Some(&t);
            self.osc_title = Some(t);
        }
        if let Some(c) = cb.cwd.take() {
            changed |= self.cwd.as_ref() != Some(&c);
            self.cwd = Some(c);
        }
        (bell, notes, changed)
    }

    pub fn replay(&self, resume: Resume) -> Option<Vec<u8>> {
        let oldest = self.offset - self.replay.len() as u64;
        (resume.epoch == self.epoch && (oldest..=self.offset).contains(&resume.offset)).then(|| {
            self.replay
                .range((resume.offset - oldest) as usize..)
                .copied()
                .collect()
        })
    }

    pub fn snapshot(&mut self) -> Option<(ServerMsg, ServerMsg)> {
        if self.parser.callbacks().synchronized {
            return None;
        }
        let screen = self.parser.screen();
        let history_fits = self.scrollback <= 2_000
            || (!screen.alternate_screen() && screen.scrollback_len() <= 2_000);
        let bytes = if let Some(base) = &self.epoch_base
            && history_fits
        {
            // A resized epoch starts with a checkpoint of both terminal grids.
            // Replay preserves control sequences the formatted screen omits.
            let mut bytes = Vec::with_capacity(base.len() + self.replay.len());
            let (left, right) = self.replay.as_slices();
            bytes.extend_from_slice(base);
            bytes.extend_from_slice(left);
            bytes.extend_from_slice(right);
            bytes
        } else {
            self.format_screen()
        };
        let (rows, cols) = self.size;
        Some((
            ServerMsg::SnapshotBegin {
                pane: self.id,
                epoch: self.epoch,
                offset: self.offset,
                rows,
                cols,
            },
            ServerMsg::Snapshot {
                pane: self.id,
                offset: self.offset,
                bytes,
            },
        ))
    }

    fn format_screen(&mut self) -> Vec<u8> {
        let (rows, cols) = self.size;
        let screen = self.parser.screen_mut();
        let mut bytes = Vec::new();
        if screen.alternate_screen() {
            // Read the normal grid without disturbing the live parser or its
            // partial input. When the alternate app exits the normal grid returns.
            let mut normal =
                vt100::Parser::new(rows.try_into().unwrap(), cols.try_into().unwrap(), 0);
            *normal.screen_mut() = screen.clone();
            normal.process(b"\x1b[?47l");
            write_screen(normal.screen_mut(), &mut bytes);
            bytes.extend_from_slice(b"\x1b[?1049h");
        }
        write_screen(screen, &mut bytes);
        if let Some(title) = &self.osc_title {
            bytes.extend_from_slice(b"\x1b]0;");
            bytes.extend(
                title
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect::<String>()
                    .bytes(),
            );
            bytes.push(b'\x07');
        }
        bytes
    }

    pub fn reap(&mut self) -> u32 {
        let code = match &mut self.pty {
            Some(pty) => match pty.child.try_wait() {
                Ok(Some(st)) => st.exit_code(),
                _ => match pty.child.wait() {
                    Ok(st) => st.exit_code(),
                    Err(_) => 1,
                },
            },
            None => 0,
        };
        self.exited = Some(code);
        self.working = false;
        self.state = AgentState::Exited;
        code
    }

    pub fn kill(&mut self) {
        if let Some(agent) = &mut self.agent {
            agent.kill();
        }
        if self.exited.is_none()
            && let Some(Pty {
                mut child,
                writer,
                master,
            }) = self.pty.take()
        {
            let _ = child.kill();
            drop((writer, master));
            // The pane is going away: reap it here, or it stays a zombie of
            // the daemon (which the orphan reaper leaves alone).
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }

    /// Refresh foreground process, cwd and git branch from /proc.
    pub fn refresh_info(&mut self) {
        if self.exited.is_some() {
            return;
        }
        let pid = self.pty.as_ref().and_then(|pty| {
            pty.master
                .process_group_leader()
                .or_else(|| pty.child.process_id().map(|p| p as i32))
        });
        if let Some(pid) = pid {
            if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
                self.fg = comm.trim().to_string();
            }
            if let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
                self.cwd = Some(cwd);
            }
        }
        let (branch, project) = self.cwd.as_deref().and_then(git_info).unzip();
        self.branch = branch;
        self.project = project;
    }

    /// The last `n` non-empty-trailing lines of the visible screen, as text.
    pub fn screen_text(&self, n: usize) -> String {
        let text = self.parser.screen().contents();
        let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
        let end = lines
            .iter()
            .rposition(|l| !l.is_empty())
            .map_or(0, |i| i + 1);
        lines[end.saturating_sub(n)..end].join("\n")
    }

    pub fn set_ring(&mut self, kind: RingKind, message: String) {
        self.last_message = Some(message.clone()).filter(|m| !m.is_empty());
        self.state = match kind {
            RingKind::Attention => AgentState::NeedsInput,
            RingKind::Done => AgentState::Done,
        };
        self.ring = Some(Ring {
            kind,
            message,
            at: SystemTime::now(),
        });
        self.working = false;
        self.idle_armed = false;
    }

    /// The pid of the process the pane started (a session leader).
    pub fn pid(&self) -> Option<u32> {
        match &self.pty {
            Some(pty) => pty.child.process_id(),
            None => self.agent.as_ref().and_then(|a| a.pid()),
        }
    }

    pub fn meta(&self) -> PaneMeta {
        PaneMeta {
            id: self.id,
            title: self.title(),
            name: self.label.clone(),
            cwd: self.cwd.clone(),
            branch: self.branch.clone(),
            project: self.project.clone(),
            fg: self.fg.clone(),
            ring: self.ring.clone(),
            working: self.working,
            exited: self.exited,
            last_message: self.last_message.clone(),
            parent: self.parent,
            state: self.state,
            size: self.size,
            scrollback: self.scrollback,
            agent: self.agent.as_ref().map(|a| a.meta()),
        }
    }

    pub fn title(&self) -> String {
        if let Some(l) = &self.label {
            return l.clone();
        }
        if let Some(t) = self.osc_title.as_deref().filter(|t| !t.is_empty()) {
            return t.to_string();
        }
        if !self.fg.is_empty() {
            return self.fg.clone();
        }
        self.preset.clone()
    }
}

/// The branch (or short commit) checked out at `start` and the repository
/// root; for a linked worktree the root of the repository it belongs to.
fn git_info(start: &Path) -> Option<(String, PathBuf)> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        let dotgit = d.join(".git");
        let found = if dotgit.is_dir() {
            std::fs::read_to_string(dotgit.join("HEAD"))
                .ok()
                .map(|head| (head, d.to_path_buf()))
        } else if dotgit.is_file() {
            // worktree: "gitdir: /path/to/.git/worktrees/x"
            let txt = std::fs::read_to_string(&dotgit).ok()?;
            let gd = txt.trim().strip_prefix("gitdir:")?.trim();
            let gd = if Path::new(gd).is_absolute() {
                PathBuf::from(gd)
            } else {
                d.join(gd)
            };
            let main = gd
                .parent()
                .filter(|p| p.ends_with("worktrees"))
                .and_then(Path::parent)
                .filter(|p| p.file_name().is_some_and(|n| n == ".git"))
                .and_then(Path::parent)
                .map_or_else(|| d.to_path_buf(), Path::to_path_buf);
            std::fs::read_to_string(gd.join("HEAD"))
                .ok()
                .map(|head| (head, main))
        } else {
            None
        };
        if let Some((h, root)) = found {
            let h = h.trim();
            let branch = match h.strip_prefix("ref: refs/heads/") {
                Some(b) => b.to_string(),
                None => h.chars().take(7).collect(),
            };
            return Some((branch, root));
        }
        dir = d.parent();
    }
    None
}

fn write_screen(screen: &mut vt100::Screen, bytes: &mut Vec<u8>) {
    let count = screen.scrollback_len().min(2_000);
    let previous = screen.scrollback();
    let (rows, cols) = screen.size();
    for offset in (1..=count).rev() {
        screen.set_scrollback(offset);
        // Format the first visible row independently, including its attributes.
        if let Some(row) = screen.rows_formatted(0, cols.get()).next() {
            bytes.extend_from_slice(row.as_bytes());
        }
        bytes.extend_from_slice(b"\x1b[m\r\n");
    }
    if count != 0 {
        // Move the remaining history above the viewport before repainting the screen.
        for _ in 1..rows.get() {
            bytes.extend_from_slice(b"\r\n");
        }
    }
    screen.set_scrollback(0);
    bytes.extend_from_slice(screen.state_formatted().as_bytes());
    screen.set_scrollback(previous);
}

#[cfg(test)]
mod tests {
    use super::git_info;

    #[test]
    fn git_info_reports_the_main_repository_of_a_worktree() {
        let root = std::env::temp_dir().join(format!("perch-git-info-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let gitdir = repo.join(".git/worktrees/feature");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feature\n").unwrap();
        let tree = root.join("trees/feature");
        std::fs::create_dir_all(tree.join("src")).unwrap();
        std::fs::write(tree.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();

        assert_eq!(
            git_info(&repo.join("sub")),
            Some(("main".into(), repo.clone()))
        );
        assert_eq!(
            git_info(&tree.join("src")),
            Some(("feature".into(), repo.clone()))
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}

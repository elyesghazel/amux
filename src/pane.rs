//! One pane: a PTY, the process in it and the vt100 screen it draws on.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::Instant;

use anyhow::{Context, Result};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::event::AppEvent;
use crate::layout::PaneId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RingKind {
    /// The agent is blocked on you (permission, question, bell).
    Attention,
    /// The agent finished its turn.
    Done,
}

/// What an agent is doing, as other agents see it. Unlike a ring this is not
/// cleared when you look at the pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    /// Started, no hook or ring yet.
    Starting,
    Working,
    /// Finished its turn.
    Done,
    /// Blocked on a person: permission prompt, question.
    NeedsInput,
    Exited,
}

impl AgentState {
    pub fn as_str(self) -> &'static str {
        match self {
            AgentState::Starting => "running",
            AgentState::Working => "working",
            AgentState::Done => "done",
            AgentState::NeedsInput => "needs_input",
            AgentState::Exited => "exited",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Ring {
    pub kind: RingKind,
    pub message: String,
    pub at: Instant,
}

/// Collects what the vt100 parser reports while processing output.
#[derive(Default)]
pub struct Callbacks {
    pub bell: bool,
    pub title: Option<String>,
    pub cwd: Option<PathBuf>,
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

pub struct Pane {
    pub id: PaneId,
    pub parser: vt100::Parser<Callbacks>,
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    pub size: (u16, u16),
    pub preset: String,
    pub osc_title: Option<String>,
    pub cwd: Option<PathBuf>,
    pub branch: Option<String>,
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
    /// Lines scrolled back from the bottom.
    pub scroll: usize,
    pub exited: Option<u32>,
    pub last_message: Option<String>,
    /// Name given by whoever spawned it ("tests", "docs").
    pub label: Option<String>,
    /// The pane whose agent spawned this one.
    pub parent: Option<PaneId>,
    pub state: AgentState,
    /// Final message of the agent's last turn (from the Stop hook transcript).
    pub reply: Option<String>,
}

pub struct SpawnSpec<'a> {
    pub command: &'a [String],
    pub cwd: Option<&'a Path>,
    pub env: Vec<(String, String)>,
}

impl Pane {
    pub fn spawn(
        id: PaneId,
        preset: &str,
        spec: SpawnSpec,
        rows: u16,
        cols: u16,
        scrollback: usize,
        tx: Sender<AppEvent>,
    ) -> Result<Pane> {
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
        cmd.env("TERM_PROGRAM", "amux");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        cmd.env("AMUX_PANE", id.to_string());
        for (k, v) in spec.env {
            cmd.env(k, v);
        }

        let child = pair
            .slave
            .spawn_command(cmd)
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
                        if tx.send(AppEvent::Output(id, buf[..n].to_vec())).is_err() {
                            return;
                        }
                    }
                }
            }
            let _ = tx.send(AppEvent::Exited(id));
        });

        let parser = vt100::Parser::new_with_callbacks(
            rows.try_into().unwrap(),
            cols.try_into().unwrap(),
            scrollback,
            Callbacks::default(),
        );

        Ok(Pane {
            id,
            parser,
            writer,
            master: pair.master,
            child,
            size: (rows, cols),
            preset: preset.to_string(),
            osc_title: None,
            cwd: spec.cwd.map(Path::to_path_buf),
            branch: None,
            fg: String::new(),
            ring: None,
            working: false,
            last_output: None,
            hooked: false,
            idle_armed: false,
            scroll: 0,
            exited: None,
            last_message: None,
            label: None,
            parent: None,
            state: AgentState::Starting,
            reply: None,
        })
    }

    pub fn write(&mut self, bytes: &[u8]) {
        if self.exited.is_some() {
            return;
        }
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(2), cols.max(2));
        if (rows, cols) == self.size {
            return;
        }
        self.size = (rows, cols);
        self.parser
            .set_size(rows.try_into().unwrap(), cols.try_into().unwrap());
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    /// Feed output into the screen. Returns notifications it raised.
    pub fn process(&mut self, bytes: &[u8]) -> (bool, Vec<(String, String)>) {
        self.parser.process(bytes);
        self.last_output = Some(Instant::now());
        let cb = self.parser.callbacks_mut();
        let bell = std::mem::take(&mut cb.bell);
        let notes = std::mem::take(&mut cb.notes);
        if let Some(t) = cb.title.take() {
            self.osc_title = Some(t);
        }
        if let Some(c) = cb.cwd.take() {
            self.cwd = Some(c);
        }
        (bell, notes)
    }

    pub fn reap(&mut self) -> u32 {
        let code = match self.child.try_wait() {
            Ok(Some(st)) => st.exit_code(),
            _ => match self.child.wait() {
                Ok(st) => st.exit_code(),
                Err(_) => 1,
            },
        };
        self.exited = Some(code);
        self.working = false;
        self.state = AgentState::Exited;
        code
    }

    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }

    /// Refresh foreground process, cwd and git branch from /proc.
    pub fn refresh_info(&mut self) {
        if self.exited.is_some() {
            return;
        }
        let pid = self
            .master
            .process_group_leader()
            .or_else(|| self.child.process_id().map(|p| p as i32));
        if let Some(pid) = pid {
            if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
                self.fg = comm.trim().to_string();
            }
            if let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) {
                self.cwd = Some(cwd);
            }
        }
        self.branch = self.cwd.as_deref().and_then(git_branch);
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

    pub fn app_cursor(&self) -> bool {
        self.parser.screen().application_cursor()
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
            at: Instant::now(),
        });
        self.working = false;
        self.idle_armed = false;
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

fn git_branch(start: &Path) -> Option<String> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        let dotgit = d.join(".git");
        let head = if dotgit.is_dir() {
            std::fs::read_to_string(dotgit.join("HEAD")).ok()
        } else if dotgit.is_file() {
            // worktree: "gitdir: /path/to/.git/worktrees/x"
            let txt = std::fs::read_to_string(&dotgit).ok()?;
            let gd = txt.trim().strip_prefix("gitdir:")?.trim();
            let gd = if Path::new(gd).is_absolute() {
                PathBuf::from(gd)
            } else {
                d.join(gd)
            };
            std::fs::read_to_string(gd.join("HEAD")).ok()
        } else {
            None
        };
        if let Some(h) = head {
            let h = h.trim();
            return Some(match h.strip_prefix("ref: refs/heads/") {
                Some(b) => b.to_string(),
                None => h.chars().take(7).collect(),
            });
        }
        dir = d.parent();
    }
    None
}

pub fn shorten_path(p: &Path) -> String {
    let s = p.display().to_string();
    if let Ok(home) = std::env::var("HOME") {
        if s == home {
            return "~".into();
        }
        if let Some(rest) = s.strip_prefix(&format!("{home}/")) {
            return format!("~/{rest}");
        }
    }
    s
}

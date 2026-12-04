//! The TUI's left column (#98), laid out like the web sidebar: Needs you,
//! workspaces with their agents, rooms, and the watchers and schedules at the
//! bottom left. Rows, their place on screen, and the keys that walk them.

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;

use super::{Activity, App, Overlay, activity};
use crate::layout::PaneId;
use crate::proto::{ItemStatus, RunStatus, ScheduleMeta, WatcherMeta};

/// Agent rows shown under one workspace in the sidebar.
pub const MAX_AGENT_ROWS: usize = 8;

/// A watcher or a schedule, by its daemon id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Watch {
    Watcher(u64),
    Schedule(u64),
}

/// One sidebar row (see `App::sidebar_rows` and `App::watch_rows`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideRow {
    NewTask,
    Group(String),
    /// A line that only says something ("Nothing needs you").
    Note(String),
    Project(String),
    Ws(usize),
    Message(usize),
    Pane {
        ws: usize,
        id: PaneId,
        depth: usize,
    },
    /// A thread with mentioned profiles (#36).
    Room {
        thread: PaneId,
        handles: String,
    },
    Watch(Watch),
    Gap,
}

/// What opening a sidebar row selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideHit {
    NewTask,
    Ws(usize),
    Pane(PaneId),
    Room(PaneId),
    Watch(Watch),
}

impl SideRow {
    pub fn hit(&self) -> Option<SideHit> {
        Some(match self {
            SideRow::NewTask => SideHit::NewTask,
            SideRow::Ws(i) => SideHit::Ws(*i),
            SideRow::Pane { id, .. } => SideHit::Pane(*id),
            SideRow::Room { thread, .. } => SideHit::Room(*thread),
            SideRow::Watch(w) => SideHit::Watch(*w),
            _ => return None,
        })
    }
}

/// The column as it is on screen: each visible row with its line, and where
/// the footer goes.
pub struct SideLayout {
    pub rows: Vec<(u16, SideRow, bool)>,
    pub footer: Option<u16>,
}

/// What a watcher or schedule row says at a glance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchState {
    Waits,
    Working,
    Ok,
    Failed,
    Idle,
    Off,
}

impl App {
    /// The column above the watchers: new task, "Needs you", project folders
    /// with their workspaces and panes (helpers below their parent), Settled
    /// and the rooms.
    pub fn sidebar_rows(&self) -> Vec<SideRow> {
        let mut rows = vec![SideRow::NewTask, SideRow::Gap];
        let live = |id: &PaneId| {
            self.views
                .get(id)
                .is_some_and(|p| !p.meta.agent.as_ref().is_some_and(|a| a.settled))
        };
        let mut needs = vec![];
        for i in 0..self.workspaces.len() {
            for id in self.ws_panes(i) {
                if live(&id)
                    && self.views.get(&id).is_some_and(|p| {
                        matches!(activity(&p.meta), Activity::Needs | Activity::Parked)
                    })
                {
                    needs.push(SideRow::Pane {
                        ws: i,
                        id,
                        depth: 0,
                    });
                }
            }
        }
        needs.extend(
            self.watches()
                .into_iter()
                .filter(|w| self.watch_state(*w).0 == WatchState::Waits)
                .map(SideRow::Watch),
        );
        rows.push(SideRow::Group("Needs you".into()));
        if needs.is_empty() {
            rows.push(SideRow::Note("Nothing needs you".into()));
        }
        rows.extend(needs);
        rows.push(SideRow::Gap);
        rows.push(SideRow::Group("Workspaces".into()));
        let mut projects: Vec<(String, Vec<usize>)> = vec![];
        for i in 0..self.workspaces.len() {
            let key = self
                .views
                .get(&self.workspaces[i].focus)
                .and_then(|p| p.meta.project.as_ref())
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            match projects.iter_mut().find(|(k, _)| *k == key) {
                Some((_, list)) => list.push(i),
                None => projects.push((key, vec![i])),
            }
        }
        projects.sort_by_key(|(k, _)| k.is_empty());
        if projects.is_empty() {
            rows.push(SideRow::Note("None open".into()));
        }
        for (key, list) in projects {
            rows.push(SideRow::Project(if key.is_empty() {
                "other".into()
            } else {
                crate::markdown::clean(&key)
            }));
            for i in list {
                rows.push(SideRow::Ws(i));
                if self.cfg.sidebar.show_message && self.ws_message(i).is_some() {
                    rows.push(SideRow::Message(i));
                }
                let panes: Vec<PaneId> = self.ws_panes(i).into_iter().filter(live).collect();
                if panes.len() > 1 {
                    for (id, depth) in self.tree(&panes).into_iter().take(MAX_AGENT_ROWS) {
                        rows.push(SideRow::Pane {
                            ws: i,
                            id,
                            depth: depth + 1,
                        });
                    }
                }
            }
        }
        let settled: Vec<SideRow> = (0..self.workspaces.len())
            .flat_map(|i| self.ws_panes(i).into_iter().map(move |id| (i, id)))
            .filter(|(_, id)| !live(id))
            .map(|(ws, id)| SideRow::Pane { ws, id, depth: 0 })
            .collect();
        if !settled.is_empty() {
            rows.push(SideRow::Gap);
            rows.push(SideRow::Group("Settled".into()));
            rows.extend(settled);
        }
        if self.has_feature("rooms") {
            rows.push(SideRow::Gap);
            rows.push(SideRow::Group("Rooms".into()));
            let rooms = self.rooms();
            if rooms.is_empty() {
                rows.push(SideRow::Note("@mention a profile".into()));
            }
            rows.extend(
                rooms
                    .into_iter()
                    .map(|(thread, handles)| SideRow::Room { thread, handles }),
            );
        }
        rows
    }

    /// Threads that have profile sessions, with who is in them.
    pub fn rooms(&self) -> Vec<(PaneId, String)> {
        let mut rooms: Vec<(PaneId, Vec<(PaneId, String)>)> = vec![];
        for (id, p) in &self.views {
            let Some(profile) = p.meta.agent.as_ref().and_then(|a| a.profile.as_ref()) else {
                continue;
            };
            let Some(thread) = p
                .meta
                .parent
                .filter(|t| self.agent_meta(*t).is_some_and(|a| a.profile.is_none()))
            else {
                continue;
            };
            let member = (*id, format!("@{}", crate::markdown::clean(&profile.handle)));
            match rooms.iter_mut().find(|(t, _)| *t == thread) {
                Some((_, members)) => members.push(member),
                None => rooms.push((thread, vec![member])),
            }
        }
        rooms.sort_by_key(|r| r.0);
        rooms
            .into_iter()
            .map(|(thread, mut members)| {
                members.sort_by_key(|m| m.0);
                let handles: Vec<String> = members.into_iter().map(|m| m.1).collect();
                (thread, handles.join(" "))
            })
            .collect()
    }

    /// Every watcher, then every schedule.
    pub fn watches(&self) -> Vec<Watch> {
        self.watchers
            .iter()
            .filter_map(|w| w.spec.id.map(Watch::Watcher))
            .chain(
                self.schedules
                    .iter()
                    .filter_map(|s| s.spec.id.map(Watch::Schedule)),
            )
            .collect()
    }

    pub fn watcher(&self, id: u64) -> Option<&WatcherMeta> {
        self.watchers.iter().find(|w| w.spec.id == Some(id))
    }

    pub fn schedule(&self, id: u64) -> Option<&ScheduleMeta> {
        self.schedules.iter().find(|s| s.spec.id == Some(id))
    }

    /// The name of a watcher or schedule, safe to draw.
    pub fn watch_name(&self, w: Watch) -> String {
        crate::markdown::clean(match w {
            Watch::Watcher(id) => self.watcher(id).map_or("", |w| w.spec.name.as_str()),
            Watch::Schedule(id) => self.schedule(id).map_or("", |s| s.spec.name.as_str()),
        })
    }

    /// The state dot and the short meta: "1 waits", "next 12:00", "ran 06:00, ok".
    pub fn watch_state(&self, w: Watch) -> (WatchState, String) {
        match w {
            Watch::Watcher(id) => {
                let Some(w) = self.watcher(id) else {
                    return (WatchState::Idle, String::new());
                };
                let count =
                    |f: fn(ItemStatus) -> bool| w.items.iter().filter(|i| f(i.status)).count();
                let waits = count(|s| {
                    matches!(
                        s,
                        ItemStatus::Pending | ItemStatus::Review | ItemStatus::NeedsYou
                    )
                });
                if waits > 0 {
                    return (WatchState::Waits, format!("{waits} waits"));
                }
                if count(|s| {
                    matches!(
                        s,
                        ItemStatus::Queued
                            | ItemStatus::Starting
                            | ItemStatus::Running
                            | ItemStatus::Finishing
                            | ItemStatus::Publishing
                    )
                }) > 0
                {
                    return (WatchState::Working, "running".into());
                }
                if !w.spec.enabled {
                    return (WatchState::Off, "off".into());
                }
                if w.error.is_some() {
                    return (WatchState::Failed, "check failed".into());
                }
                if let Some(i) = w.items.iter().find(|i| i.status.ended()) {
                    let at = self.when(i.ended_ms.unwrap_or(i.created_ms));
                    return match i.status {
                        ItemStatus::Failed => (WatchState::Failed, format!("ran {at}, failed")),
                        ItemStatus::Rejected => (WatchState::Idle, format!("{at}, rejected")),
                        _ => (WatchState::Ok, format!("ran {at}, ok")),
                    };
                }
                match w.last_poll {
                    Some(t) => (WatchState::Idle, format!("seen {}", self.when(t))),
                    None => (WatchState::Idle, "new".into()),
                }
            }
            Watch::Schedule(id) => {
                let Some(s) = self.schedule(id) else {
                    return (WatchState::Idle, String::new());
                };
                let last = s.runs.iter().find(|r| r.status != RunStatus::Skipped);
                match last.map(|r| r.status) {
                    Some(RunStatus::NeedsYou) => return (WatchState::Waits, "1 waits".into()),
                    Some(RunStatus::Running) => return (WatchState::Working, "running".into()),
                    Some(RunStatus::Limit) => return (WatchState::Idle, "at the limit".into()),
                    _ => {}
                }
                if !s.spec.enabled {
                    return (WatchState::Off, "off".into());
                }
                let ran = last.map(|r| (r.status, self.when(r.ended_ms.unwrap_or(r.started_ms))));
                match (ran, s.next_run) {
                    (Some((RunStatus::Failed, at)), _) => {
                        (WatchState::Failed, format!("ran {at}, failed"))
                    }
                    (_, Some(next)) => (WatchState::Idle, format!("next {}", self.when(next))),
                    (Some((_, at)), None) => (WatchState::Ok, format!("ran {at}, ok")),
                    (None, None) => (WatchState::Idle, "never".into()),
                }
            }
        }
    }

    /// "12:00" within a day of now, else "6 Dec". Snapshot tests fix the
    /// clock and read it as UTC.
    pub fn when(&self, ms: u64) -> String {
        let secs = (ms / 1000) as libc::time_t;
        let tm = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            if self.now_ms.is_some() {
                libc::gmtime_r(&secs, &mut tm);
            } else {
                libc::localtime_r(&secs, &mut tm);
            }
            tm
        };
        if ms.abs_diff(self.clock_ms()) < 24 * 3600 * 1000 {
            format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
        } else {
            const MONTHS: [&str; 12] = [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ];
            format!("{} {}", tm.tm_mday, MONTHS[tm.tm_mon.clamp(0, 11) as usize])
        }
    }

    /// The bottom section: always there when the daemon has watchers or
    /// schedules.
    pub fn watch_rows(&self) -> Vec<SideRow> {
        if !self.has_feature("watchers") && !self.has_feature("schedules") {
            return vec![];
        }
        let mut rows: Vec<SideRow> = self.watches().into_iter().map(SideRow::Watch).collect();
        if rows.is_empty() {
            rows.push(SideRow::Note("None yet".into()));
        }
        rows
    }

    /// Every row that can be opened, top to bottom.
    pub fn side_hits(&self) -> Vec<SideHit> {
        self.sidebar_rows()
            .iter()
            .chain(self.watch_rows().iter())
            .filter_map(SideRow::hit)
            .collect()
    }

    /// Where the keyboard cursor is among `side_hits`. It stays on its row
    /// while rows above it come and go.
    pub fn side_cursor(&self) -> Option<usize> {
        let (at, hit) = self.side_sel?;
        let hits = self.side_hits();
        if hits.get(at) == Some(&hit) {
            return Some(at);
        }
        hits.iter()
            .position(|h| *h == hit)
            .or_else(|| hits.len().checked_sub(1).map(|last| at.min(last)))
    }

    /// Places the column's rows in `sb`: a head line, the list (it scrolls),
    /// the watchers pinned above the footer.
    pub fn side_layout(&self, sb: Rect) -> SideLayout {
        let upper = self.sidebar_rows();
        let watch = self.watch_rows();
        let cursor = self.side_cursor();
        let upper_hits = upper.iter().filter(|r| r.hit().is_some()).count();
        let h = sb.height as usize;
        let head = 2.min(h);
        let footer = (h > 4).then(|| sb.bottom() - 1);
        let below = h - head - usize::from(footer.is_some());
        // The watchers keep up to a third of the column, and never all of it.
        let (watch_h, title) = if watch.is_empty() || below < 6 {
            (0, 0)
        } else {
            (watch.len().min((h / 3).max(2)).min(below - 4), 2)
        };
        let upper_h = below - watch_h - title;

        // The index of the row holding the `n`th openable row.
        let nth = |rows: &[SideRow], n: usize| {
            rows.iter()
                .enumerate()
                .filter(|(_, r)| r.hit().is_some())
                .nth(n)
                .map(|(i, _)| i)
        };
        let scroll = |len: usize, height: usize, keep: Option<usize>| {
            keep.map_or(0, |k| (k + 2).saturating_sub(height))
                .min(len.saturating_sub(height))
        };
        let upper_cursor = cursor.filter(|c| *c < upper_hits);
        let keep = match upper_cursor {
            Some(c) => nth(&upper, c),
            None => upper.iter().position(|r| *r == SideRow::Ws(self.active)),
        };
        let from = scroll(upper.len(), upper_h, keep);
        let upper_sel = upper_cursor.and_then(|c| nth(&upper, c));
        let mut rows = vec![];
        let shown = upper.into_iter().enumerate().skip(from).take(upper_h);
        for (y, (i, row)) in (sb.y + head as u16..).zip(shown) {
            rows.push((y, row, upper_sel == Some(i)));
        }
        if watch_h > 0 {
            let watch_sel = cursor
                .and_then(|c| c.checked_sub(upper_hits))
                .and_then(|c| nth(&watch, c));
            let from = scroll(watch.len(), watch_h, watch_sel);
            let y = sb.bottom() - u16::from(footer.is_some()) - watch_h as u16 - 1;
            let more = watch.len() - watch_h;
            rows.push((
                y,
                SideRow::Group(if more > 0 {
                    format!("Watchers · {}", watch.len())
                } else {
                    "Watchers".into()
                }),
                false,
            ));
            let shown = watch.into_iter().enumerate().skip(from).take(watch_h);
            for (y, (i, row)) in (y + 1..).zip(shown) {
                rows.push((y, row, watch_sel == Some(i)));
            }
        }
        SideLayout { rows, footer }
    }

    /// Show the column and give it the keys.
    pub(super) fn focus_sidebar(&mut self) {
        if self.side_sel.is_some() {
            self.leave_sidebar();
            return;
        }
        if self.narrow {
            self.sidebar_peek = true;
        } else {
            self.cfg.sidebar.visible = true;
        }
        let hits = self.side_hits();
        // Start on what needs you, else on the open workspace.
        let at = hits
            .iter()
            .position(|h| matches!(h, SideHit::Pane(_) | SideHit::Watch(_)))
            .filter(|_| self.tallies().1 > 0)
            .or_else(|| hits.iter().position(|h| *h == SideHit::Ws(self.active)))
            .unwrap_or(0);
        self.side_sel = hits.get(at).map(|h| (at, *h));
        self.layout(self.area);
    }

    pub(super) fn leave_sidebar(&mut self) {
        self.side_sel = None;
        if self.narrow {
            self.sidebar_peek = false;
        }
        self.layout(self.area);
    }

    /// Keys while the column has them.
    pub(super) fn sidebar_key(&mut self, k: KeyEvent) {
        let hits = self.side_hits();
        let Some(at) = self.side_cursor() else {
            self.leave_sidebar();
            return;
        };
        let n = hits.len();
        let to = match k.code {
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => (at + 1) % n,
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => (at + n - 1) % n,
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => n - 1,
            KeyCode::PageDown => (at + 10).min(n - 1),
            KeyCode::PageUp => at.saturating_sub(10),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                self.leave_sidebar();
                self.open_hit(hits[at]);
                return;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                self.leave_sidebar();
                return;
            }
            _ => return,
        };
        self.side_sel = Some((to, hits[to]));
        self.layout(self.area);
    }

    pub(super) fn open_hit(&mut self, hit: SideHit) {
        match hit {
            SideHit::NewTask => self.home_shown = true,
            SideHit::Ws(i) => {
                self.home_shown = false;
                self.set_active(i);
            }
            SideHit::Pane(id) | SideHit::Room(id) => {
                self.home_shown = false;
                self.focus_pane(id);
            }
            SideHit::Watch(watch) => self.overlay = Overlay::Watch { watch, sel: 0 },
        }
        if self.narrow && self.sidebar_peek {
            self.sidebar_peek = false;
        }
        self.layout(self.area);
    }

    /// The panes of a watcher's items or a schedule's runs, newest first, as
    /// the detail lists them (None: nothing to jump to).
    pub fn watch_panes(&self, watch: Watch) -> Vec<Option<PaneId>> {
        let open = |p: Option<PaneId>| p.filter(|p| self.views.contains_key(p));
        match watch {
            Watch::Watcher(id) => self
                .watcher(id)
                .map(|w| w.items.iter().map(|i| open(i.pane)).collect())
                .unwrap_or_default(),
            Watch::Schedule(id) => self
                .schedule(id)
                .map(|s| s.runs.iter().map(|r| open(r.pane)).collect())
                .unwrap_or_default(),
        }
    }

    /// Keys in a watcher's or schedule's detail. It only reads: approving and
    /// editing stay in the web and desktop clients.
    pub(super) fn watch_key(&mut self, k: KeyEvent, watch: Watch, sel: usize) -> Overlay {
        let panes = self.watch_panes(watch);
        let n = panes.len().max(1);
        match k.code {
            KeyCode::Down | KeyCode::Char('j') => Overlay::Watch {
                watch,
                sel: (sel + 1).min(n - 1),
            },
            KeyCode::Up | KeyCode::Char('k') => Overlay::Watch {
                watch,
                sel: sel.saturating_sub(1),
            },
            KeyCode::Enter => match panes.get(sel).copied().flatten() {
                Some(pane) => {
                    self.home_shown = false;
                    self.focus_pane(pane);
                    Overlay::None
                }
                None => {
                    self.flash("no open pane for this one", false);
                    Overlay::Watch { watch, sel }
                }
            },
            _ => Overlay::None,
        }
    }
}

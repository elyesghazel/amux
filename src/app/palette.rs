//! The command palette (Ctrl+K, #98): the web palette's commands the TUI
//! has, plus jumping to workspaces, agents, terminals and watchers.
//! `>` keeps to commands, `@` to agents and terminals.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{Action, App, Confirm, Overlay, Watch, agent::safe_default};
use crate::keys;
use crate::layout::{Dir, PaneId};
use crate::markdown::clean;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    Run(Action),
    /// The home prompt for a new agent of this provider.
    NewAgent(&'static str),
    CloseWorkspace,
    Workspace(usize),
    Pane(PaneId),
    Watch(Watch),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteItem {
    pub group: &'static str,
    pub label: String,
    pub hint: String,
    pub pick: Pick,
}

/// Where the selection is: on `picked` if it is still listed, else at `sel`.
pub fn selected(items: &[PaletteItem], sel: usize, picked: Option<Pick>) -> usize {
    picked
        .and_then(|p| items.iter().position(|i| i.pick == p))
        .unwrap_or(sel)
}

/// The most the search box holds.
const MAX_QUERY: usize = 80;

impl App {
    /// The keys bound to `action`, for the palette's right column.
    pub fn key_hint(&self, action: Action) -> String {
        let find = |table: &std::collections::BTreeMap<String, Vec<String>>| {
            table
                .iter()
                .find(|(name, _)| Action::parse(name) == Some(action))
                .and_then(|(_, specs)| specs.first())
                .map(|s| keys::describe(s))
        };
        match find(&self.cfg.keys.prefix) {
            Some(k) => format!("{} {k}", keys::describe(&self.cfg.prefix)),
            None => find(&self.cfg.keys.direct).unwrap_or_default(),
        }
    }

    fn palette_commands(&self) -> Vec<PaletteItem> {
        use Action::*;
        let item = |label: &str, pick: Pick| PaletteItem {
            group: "command",
            label: label.into(),
            hint: match pick {
                Pick::Run(a) => self.key_hint(a),
                _ => String::new(),
            },
            pick,
        };
        let mut out = vec![item("New task", Pick::Run(Home))];
        if self.has_feature("agents") {
            out.push(item("New Claude agent", Pick::NewAgent("claude")));
            out.push(item("New Codex agent", Pick::NewAgent("codex")));
        }
        out.push(item("New workspace", Pick::Run(NewWorkspace)));
        out.push(item("Launch a preset", Pick::Run(Launcher)));
        let focused = self.focused();
        if focused.is_some_and(|id| self.agent_meta(id).is_some()) {
            out.push(item("Continue in a new thread", Pick::Run(ContinueThread)));
            out.push(item("Permission mode", Pick::Run(ModePicker)));
        }
        if focused.is_some() {
            out.push(item("Split right", Pick::Run(SplitRight)));
            out.push(item("Split down", Pick::Run(SplitDown)));
            out.push(item("Zoom pane", Pick::Run(Zoom)));
            out.push(item("Focus pane to the left", Pick::Run(Focus(Dir::Left))));
            out.push(item(
                "Focus pane to the right",
                Pick::Run(Focus(Dir::Right)),
            ));
            out.push(item("Close pane", Pick::Run(ClosePane)));
            out.push(item("Rename workspace", Pick::Run(RenameWorkspace)));
            out.push(item("Close workspace", Pick::CloseWorkspace));
            out.push(item("Next workspace", Pick::Run(NextWorkspace)));
            out.push(item("Previous workspace", Pick::Run(PrevWorkspace)));
            out.push(item("Scroll back", Pick::Run(ScrollMode)));
        }
        out.push(item("Jump to what needs you", Pick::Run(NextAttention)));
        out.push(item("Notification inbox", Pick::Run(Inbox)));
        out.push(item("Show or hide the sidebar", Pick::Run(ToggleSidebar)));
        out.push(item("Walk the sidebar", Pick::Run(FocusSidebar)));
        out.push(item("Settings", Pick::Run(Settings)));
        out.push(item("Help: every key", Pick::Run(Help)));
        out.push(item("Detach", Pick::Run(Detach)));
        out
    }

    fn palette_places(&self, panes_only: bool) -> Vec<PaletteItem> {
        let mut out = vec![];
        for (i, ws) in self.workspaces.iter().enumerate() {
            let ws_name = clean(&self.ws_name(i));
            if !panes_only {
                out.push(PaletteItem {
                    group: "workspace",
                    label: ws_name.clone(),
                    hint: self.key_hint(Action::Workspace(i)),
                    pick: Pick::Workspace(i),
                });
            }
            let mut ids = vec![];
            ws.root.panes(&mut ids);
            ids.extend(
                self.views
                    .values()
                    .filter(|p| p.meta.parent.is_some_and(|f| ws.root.contains(f)))
                    .map(|p| p.meta.id)
                    .filter(|id| !ws.root.contains(*id)),
            );
            for id in ids {
                let Some(p) = self.views.get(&id) else {
                    continue;
                };
                out.push(PaletteItem {
                    group: if p.meta.agent.is_some() {
                        "agent"
                    } else {
                        "terminal"
                    },
                    label: clean(p.title()),
                    hint: ws_name.clone(),
                    pick: Pick::Pane(id),
                });
            }
        }
        if !panes_only {
            for w in self.watches() {
                out.push(PaletteItem {
                    group: match w {
                        Watch::Watcher(_) => "watcher",
                        Watch::Schedule(_) => "schedule",
                    },
                    label: self.watch_name(w),
                    hint: self.watch_state(w).1,
                    pick: Pick::Watch(w),
                });
            }
        }
        out
    }

    /// What `query` finds: every word must be in the group, label or hint.
    pub fn palette_items(&self, query: &str) -> Vec<PaletteItem> {
        let (items, query) = if let Some(q) = query.strip_prefix('>') {
            (self.palette_commands(), q)
        } else if let Some(q) = query.strip_prefix('@') {
            (self.palette_places(true), q)
        } else {
            let mut all = self.palette_commands();
            all.extend(self.palette_places(false));
            (all, query)
        };
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        items
            .into_iter()
            .filter(|i| {
                let text = format!("{} {} {}", i.group, i.label, i.hint).to_lowercase();
                words.iter().all(|w| text.contains(w))
            })
            .collect()
    }

    pub(super) fn palette_key(
        &mut self,
        k: KeyEvent,
        mut query: String,
        sel: usize,
        picked: Option<Pick>,
    ) -> Overlay {
        let items = self.palette_items(&query);
        let sel = selected(&items, sel, picked);
        let n = items.len();
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let step = |by: usize| Some(if n == 0 { 0 } else { (sel + by) % n });
        let moved = match k.code {
            KeyCode::Esc => return Overlay::None,
            KeyCode::Char('k' | 'c') if ctrl => return Overlay::None,
            KeyCode::Enter => {
                // Only what was shown as selected: the list may have shifted
                // (panes, watchers, the focused pane's kind) since the draw.
                let item = match picked {
                    Some(p) => items.iter().find(|i| i.pick == p),
                    None => items.get(sel),
                };
                if let Some(item) = item {
                    self.pick(item.pick);
                }
                // What was picked may have opened its own overlay.
                return std::mem::replace(&mut self.overlay, Overlay::None);
            }
            KeyCode::Down | KeyCode::Tab => step(1),
            KeyCode::Char('n') if ctrl => step(1),
            KeyCode::Up | KeyCode::BackTab => step(n.saturating_sub(1)),
            KeyCode::Char('p') if ctrl => step(n.saturating_sub(1)),
            KeyCode::Backspace => {
                query.pop();
                Some(0)
            }
            KeyCode::Char(c) if !ctrl && query.chars().count() < MAX_QUERY => {
                query.push(c);
                Some(0)
            }
            _ => None,
        };
        let sel = moved.unwrap_or(sel);
        let picked = self.palette_items(&query).get(sel).map(|i| i.pick);
        Overlay::Palette { query, sel, picked }
    }

    fn pick(&mut self, pick: Pick) {
        match pick {
            Pick::Run(Action::Home) => self.home_shown = true,
            Pick::Run(a) => self.run(a),
            Pick::NewAgent(provider) => {
                if self.home.provider != provider {
                    self.home.provider = provider.into();
                    self.home.mode = safe_default(provider).into();
                    self.home.bypass_confirmed = false;
                    self.home.model = None;
                }
                self.home.field = 0;
                self.home_shown = true;
            }
            Pick::CloseWorkspace => {
                if let Some(ws) = self.ws().map(|w| w.id) {
                    self.overlay = Overlay::Confirm(Confirm::CloseWorkspace(ws));
                }
            }
            Pick::Workspace(i) => {
                self.home_shown = false;
                self.run(Action::Workspace(i));
            }
            Pick::Pane(id) => {
                self.home_shown = false;
                self.focus_pane(id);
            }
            Pick::Watch(watch) => self.overlay = Overlay::Watch { watch, sel: 0 },
        }
    }
}

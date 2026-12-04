//! What the agent composer completes (#82, #36): `/command`, `@path` and
//! `@profile` in a popup above the input, and sending a message to the
//! profiles it names. The daemon's lists come from the agent and its folder,
//! so they are checked again here and only ever shown and inserted as text.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;

use super::App;
use crate::chat;
use crate::layout::PaneId;
use crate::markdown::clean;
use crate::proto::{ClientMsg, Request};

/// Most entries the popup shows.
pub const MENU: usize = 8;
const MAX_FILES: usize = 30;
const MAX_COMMANDS: usize = 500;
/// Most profiles one message names (the daemon's limit).
const MAX_ADDRESSED: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub hint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub handle: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub label: String,
    pub detail: String,
    /// Replaces the draft from `start` on.
    pub insert: String,
    pub start: usize,
    /// A command typed out in full: Enter sends it.
    pub typed: bool,
}

/// A request the composer waits for.
pub(super) enum Asked {
    Commands(PaneId),
    Files(PaneId, String),
    Profiles,
    Room(PaneId, String),
}

#[derive(Default)]
pub(super) struct Composer {
    asked: std::collections::HashMap<u64, Asked>,
    commands: std::collections::HashMap<PaneId, Vec<SlashCommand>>,
    profiles: Vec<Profile>,
    /// The last file search and what it found.
    files: Option<(PaneId, String, Vec<String>)>,
    wanted: Option<(PaneId, String)>,
    pub(super) sel: usize,
    /// The draft Esc closed the popup for.
    dismissed: Option<(PaneId, String)>,
}

fn command_name(s: &str) -> bool {
    s.len() <= 64
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || ":_.-".contains(c))
}

fn handle_name(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The `/name` being typed: only as the whole message so far, since that is
/// where the agent reads a command.
pub fn slash_at(draft: &str) -> Option<&str> {
    let rest = draft.strip_prefix('/')?;
    rest.chars()
        .all(|c| c.is_ascii_alphanumeric() || ":_.-".contains(c))
        .then_some(rest)
}

/// The `@word` being typed at the end: where its `@` is, and the word.
pub fn at_word(draft: &str) -> Option<(usize, &str)> {
    let at = draft.rfind('@')?;
    let before = draft[..at].chars().next_back();
    let word = &draft[at + 1..];
    (before.is_none_or(|c| c.is_whitespace() || c == '(') && !word.contains(char::is_whitespace))
        .then_some((at, word))
}

/// The known profiles `text` addresses: a line that starts with `@name`, as
/// the daemon reads agents' replies. Anything else is text.
pub fn mentioned(text: &str, profiles: &[Profile]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for line in text.lines() {
        let Some(rest) = line.trim_start_matches([' ', '\t']).strip_prefix('@') else {
            continue;
        };
        let end = rest
            .find(|c: char| c.is_whitespace() || c == ',' || c == ':')
            .unwrap_or(rest.len());
        let name = &rest[..end];
        if profiles.iter().any(|p| p.handle == name) && !out.iter().any(|h| h == name) {
            out.push(name.into());
        }
    }
    out.truncate(MAX_ADDRESSED);
    out
}

fn commands_of(v: &Value) -> Vec<SlashCommand> {
    let text = |v: &Value, max: usize| -> String {
        clean(v.as_str().unwrap_or("")).chars().take(max).collect()
    };
    v["commands"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = c["name"].as_str().filter(|n| command_name(n))?;
            Some(SlashCommand {
                name: name.into(),
                description: text(&c["description"], 200),
                hint: text(&c["hint"], 80),
            })
        })
        .take(MAX_COMMANDS)
        .collect()
}

/// Plain relative paths only.
fn files_of(v: &Value) -> Vec<String> {
    v["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|p| {
            !p.is_empty()
                && p.len() <= 4096
                && !p.starts_with('/')
                && !p.contains(|c: char| c.is_whitespace() || c.is_control())
                && clean(p) == *p
                && !p.split('/').any(|s| s == "..")
        })
        .take(MAX_FILES)
        .map(String::from)
        .collect()
}

fn profiles_of(v: &Value) -> Vec<Profile> {
    v["profiles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            Some(Profile {
                handle: p["handle"].as_str().filter(|h| handle_name(h))?.into(),
                name: clean(p["name"].as_str()?),
            })
        })
        .collect()
}

impl App {
    fn ask(&mut self, what: Asked, req: Request) {
        if !self.connected() {
            return;
        }
        let id = self.next_id();
        self.composer.asked.insert(id, what);
        (self.send)(ClientMsg::Request { id, req });
    }

    pub(super) fn ask_profiles(&mut self) {
        if self.has_feature("rooms") {
            self.ask(Asked::Profiles, Request::Profiles);
        }
    }

    /// Forget what was asked of a daemon that is gone.
    pub(super) fn composer_reset(&mut self) {
        self.composer = Composer::default();
    }

    /// The draft changed from `before`: fetch what its popup needs.
    pub(super) fn composer_changed(&mut self, pane: PaneId, before: &str) {
        let draft = self.draft(pane).to_string();
        if draft == before {
            return;
        }
        self.composer.sel = 0;
        self.composer.dismissed = None;
        if !self.has_feature("composer") {
            return;
        }
        if slash_at(&draft).is_some() {
            if slash_at(before).is_none() {
                self.ask(Asked::Commands(pane), Request::AgentCommands { pane });
            }
        } else if let Some((_, word)) = at_word(&draft) {
            if at_word(before).is_none() {
                self.ask_profiles();
            }
            let wanted = (pane, word.to_string());
            if self.composer.wanted.as_ref() != Some(&wanted) {
                self.composer.wanted = Some(wanted);
                self.ask(
                    Asked::Files(pane, word.to_string()),
                    Request::AgentFiles {
                        pane,
                        query: word.to_string(),
                    },
                );
            }
        } else {
            self.composer.wanted = None;
        }
    }

    pub(super) fn composer_reply(&mut self, id: u64, result: &Result<Value, String>) {
        let Some(asked) = self.composer.asked.remove(&id) else {
            return;
        };
        let ok = result
            .as_ref()
            .ok()
            .filter(|v| v["ok"].as_bool() != Some(false));
        match (asked, ok) {
            (Asked::Commands(pane), Some(v)) => {
                self.composer.commands.insert(pane, commands_of(v));
            }
            (Asked::Files(pane, query), Some(v)) => {
                // An older search must not replace a newer one.
                if self
                    .composer
                    .wanted
                    .as_ref()
                    .is_some_and(|w| w.0 == pane && w.1 == query)
                {
                    self.composer.files = Some((pane, query, files_of(v)));
                }
            }
            (Asked::Profiles, Some(v)) => self.composer.profiles = profiles_of(v),
            (Asked::Room(pane, text), v) => {
                if v.is_none() {
                    let why = match result {
                        Ok(v) => clean(v["error"].as_str().unwrap_or("not sent")),
                        Err(e) => clean(e),
                    };
                    self.flash(why, true);
                    // Nothing typed since: the message comes back.
                    let ui = self.chats.entry(pane).or_default();
                    if ui.draft.is_empty() {
                        ui.draft = text;
                    }
                }
            }
            _ => {}
        }
    }

    fn draft(&self, pane: PaneId) -> &str {
        self.chats.get(&pane).map_or("", |c| c.draft.as_str())
    }

    /// The popup above agent pane `pane`'s input; empty when there is none.
    pub fn completions(&self, pane: PaneId) -> Vec<Completion> {
        let Some(meta) = self.agent_meta(pane) else {
            return vec![];
        };
        let answering =
            chat::open_request(meta).is_some() && !self.chats.get(&pane).is_some_and(|c| c.typing);
        let draft = self.draft(pane);
        let dismissed = self
            .composer
            .dismissed
            .as_ref()
            .is_some_and(|(p, d)| *p == pane && d == draft);
        if answering || dismissed || !self.has_feature("composer") {
            return vec![];
        }
        if let Some(query) = slash_at(draft) {
            let q = query.to_lowercase();
            let all = self.composer.commands.get(&pane);
            let all = all.map(Vec::as_slice).unwrap_or(&[]);
            // The exact name first, so Enter on a typed-out name never picks
            // a longer one.
            let rank = |c: &SlashCommand| {
                let n = c.name.to_lowercase();
                if n == q {
                    Some(0)
                } else if n.starts_with(&q) {
                    Some(1)
                } else {
                    n.contains(&q).then_some(2)
                }
            };
            let mut found: Vec<(u8, &SlashCommand)> =
                all.iter().filter_map(|c| Some((rank(c)?, c))).collect();
            found.sort_by_key(|f| f.0);
            return found
                .into_iter()
                .take(MENU)
                .map(|(rank, c)| Completion {
                    label: format!("/{}", c.name),
                    detail: [c.hint.as_str(), c.description.as_str()]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("  "),
                    insert: format!("/{} ", c.name),
                    start: 0,
                    typed: rank == 0,
                })
                .collect();
        }
        let Some((start, word)) = at_word(draft) else {
            return vec![];
        };
        let mut out = vec![];
        // Profiles are mentioned from the main thread only.
        if meta.profile.is_none() {
            let starts = |p: &&Profile| p.handle.starts_with(word);
            let named = |p: &&Profile| !starts(p) && p.name.to_lowercase().starts_with(word);
            for p in self
                .composer
                .profiles
                .iter()
                .filter(starts)
                .chain(self.composer.profiles.iter().filter(named))
            {
                out.push(Completion {
                    label: format!("@{}", p.handle),
                    detail: p.name.clone(),
                    insert: format!("@{} ", p.handle),
                    start,
                    typed: false,
                });
            }
        }
        if let Some((p, query, files)) = &self.composer.files
            && *p == pane
            && query == word
        {
            for f in files {
                out.push(Completion {
                    label: format!("@{f}"),
                    detail: String::new(),
                    // A folder gets no space: the next keys look inside it.
                    insert: if f.ends_with('/') {
                        format!("@{f}")
                    } else {
                        format!("@{f} ")
                    },
                    start,
                    typed: false,
                });
            }
        }
        out.truncate(MENU);
        out
    }

    /// Which completion is selected.
    pub fn completion_sel(&self, n: usize) -> usize {
        self.composer.sel.min(n.saturating_sub(1))
    }

    /// Keys the popup takes. False: the composer handles the key.
    pub(super) fn composer_key(&mut self, pane: PaneId, k: &KeyEvent) -> bool {
        let items = self.completions(pane);
        let n = items.len();
        if n == 0 || k.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        let sel = self.completion_sel(n);
        match k.code {
            KeyCode::Up => self.composer.sel = (sel + n - 1) % n,
            KeyCode::Down => self.composer.sel = (sel + 1) % n,
            KeyCode::Esc => {
                self.composer.dismissed = Some((pane, self.draft(pane).to_string()));
            }
            KeyCode::Tab | KeyCode::Enter => {
                let pick = &items[sel];
                if k.code == KeyCode::Enter && (!k.modifiers.is_empty() || pick.typed) {
                    return false;
                }
                let before = self.draft(pane).to_string();
                let ui = self.chats.entry(pane).or_default();
                ui.draft.truncate(pick.start);
                ui.draft.push_str(&pick.insert);
                self.composer_changed(pane, &before);
            }
            _ => return false,
        }
        true
    }

    /// Sends `text` to the profiles it names. False when it names none.
    pub(super) fn say_to_room(&mut self, pane: PaneId, text: &str) -> bool {
        if !self.has_feature("rooms") || self.agent_meta(pane).is_none_or(|m| m.profile.is_some()) {
            return false;
        }
        let handles = mentioned(text, &self.composer.profiles);
        if handles.is_empty() {
            return false;
        }
        self.ask(
            Asked::Room(pane, text.into()),
            Request::RoomSay {
                thread: pane,
                handles,
                text: text.into(),
            },
        );
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn words_being_typed() {
        assert_eq!(slash_at("/com"), Some("com"));
        assert_eq!(slash_at("/com x"), None);
        assert_eq!(slash_at("see /com"), None);
        assert_eq!(at_word("read @src/"), Some((5, "src/")));
        assert_eq!(at_word("(@a"), Some((1, "a")));
        assert_eq!(at_word("mail@host"), None);
        assert_eq!(at_word("@ada hi"), None);
    }

    #[test]
    fn only_a_line_start_addresses_a_known_profile() {
        let known = [Profile {
            handle: "ada".into(),
            name: "Ada".into(),
        }];
        assert_eq!(mentioned("  @ada: look\n@ada again", &known), ["ada"]);
        assert!(mentioned("don't ask @ada yet", &known).is_empty());
        assert!(mentioned("@adam hi\n@bob", &known).is_empty());
    }

    #[test]
    fn the_daemons_lists_are_checked_again() {
        let files = files_of(&json!({"files": [
            "src/a.rs", "/etc/passwd", "../x", "a b", "e\u{1b}[2J", "r\u{202e}s",
        ]}));
        assert_eq!(files, ["src/a.rs"]);
        let commands = commands_of(&json!({"commands": [
            {"name": "ok:go", "description": "d\u{1b}"},
            {"name": "bad name"},
            {"name": "-x"},
        ]}));
        assert_eq!(commands.len(), 1);
        assert!(!commands[0].description.contains('\u{1b}'));
        let profiles = profiles_of(&json!({"profiles": [
            {"handle": "ada", "name": "A"}, {"handle": "A B", "name": "x"},
        ]}));
        assert_eq!(profiles.len(), 1);
    }
}

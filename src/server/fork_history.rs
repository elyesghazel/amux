//! Select a verified native turn from the daemon's transcript.

use std::time::Instant;

use serde_json::{Value, json};

use crate::layout::{PaneId, inner};

use super::ClientId;
use super::agent::{AgentPane, CodexForkPoint, MAX_PROMPT, new_agent_id, valid_session_id};
use super::state::Server;
use super::store::Store;

const MAX_EVENTS: u64 = 4096;
const MAX_BYTES: usize = 4 << 20;
const PAGE: usize = 32;

const UNAVAILABLE: &str = "this turn no longer has a complete, verifiable Codex history";

pub(super) struct ForkHistory {
    pub anchor: Option<CodexForkPoint>,
    pub events: Vec<Value>,
}

pub(super) fn select(
    store: &mut Store,
    agent: &str,
    session: &str,
    event: u64,
    edit: bool,
) -> Result<ForkHistory, String> {
    select_rows(session, event, edit, |after| {
        store.events_after(agent, after, PAGE)
    })
}

impl Server {
    pub(super) fn agent_fork(
        &mut self,
        client: ClientId,
        pane: PaneId,
        expected_agent: &str,
        event: u64,
        replacement: Option<String>,
        revert_files: bool,
    ) -> Result<(), String> {
        let agent = self.active_agent_mut(pane)?;
        if agent.id != expected_agent {
            return Err("this pane now belongs to another thread".into());
        }
        let cwd = agent
            .spec
            .start_dir()?
            .canonicalize()
            .map_err(|_| "the thread folder could not be resolved")?;
        if revert_files {
            let shared = self.panes.iter().any(|(&other, session)| {
                other != pane
                    && session.agent.as_deref().is_some_and(|agent| {
                        agent.spec.cwd.as_deref().is_some_and(|path| {
                            // An unresolved path can't prove that the folders are separate.
                            path.canonicalize()
                                .map_or(true, |dir| dir.starts_with(&cwd) || cwd.starts_with(dir))
                        })
                    })
            });
            return Err(if shared {
                "cannot revert files while another thread shares this folder"
            } else {
                "no file checkpoint is available for this turn"
            }
            .into());
        }

        let agent = self.agent_mut(pane)?;
        if agent.spec.provider != "codex"
            || agent.watcher_run
            || agent.profile.is_some()
            || agent.codex_fork.is_some()
        {
            return Err("this thread does not support native forks".into());
        }
        let session = agent.session_id.clone().ok_or(UNAVAILABLE)?;
        let preset = agent.preset.clone();
        let mut spec = agent.spec.clone();
        if replacement
            .as_ref()
            .is_some_and(|text| text.trim().is_empty() || text.len() > MAX_PROMPT)
        {
            return Err("the replacement prompt is empty or too long".into());
        }
        let store = self
            .store
            .as_mut()
            .ok_or("agent history storage is required for forks")?;
        let mut history = select(
            store,
            expected_agent,
            &session,
            event,
            replacement.is_some(),
        )?;
        let workspace = self
            .ws_of(pane)
            .ok_or("the source thread has no workspace")?;
        let size = inner(self.nominal(workspace));

        spec.cwd = Some(cwd);
        spec.validate()?;
        spec.project_settings = self.folder_trusted(&spec);
        let mut fork = AgentPane::new(new_agent_id()?, spec);
        fork.preset = preset.clone();
        let immediate = history.anchor.is_none();
        fork.codex_fork = history.anchor;
        if !immediate && let Some(text) = &replacement {
            // The edit waits in memory for Codex to confirm the fork. Keep
            // its words in the history, so a failure or restart loses nothing.
            history.events.push(json!({
                "kind": "notice",
                "level": "info",
                "text": format!(
                    "Edited message, sent once Codex confirms the fork. Send it again if that fails:\n{text}"
                ),
            }));
        }
        let copy = self.spawn_structured_agent(
            &preset,
            fork,
            (size.height.max(10), size.width.max(20)),
            None,
            None,
            history.events,
        )?;
        if !immediate {
            // Set once the process runs: starting it clears this.
            self.agent_mut(copy)?.fork_replacement = replacement.clone();
        }
        self.continue_split(workspace, pane, copy);
        self.own(client, copy);
        self.focused = Some(copy);
        self.workspaces[workspace].focus = copy;
        self.publish_state();
        if immediate && let Some(text) = replacement {
            self.user_agent_prompt(copy, &text)?;
        }
        Ok(())
    }
}

impl Server {
    /// Stop forks Codex never confirmed.
    pub(super) fn forks_due(&mut self, now: Instant) {
        let late: Vec<PaneId> = self
            .panes
            .iter_mut()
            .filter_map(|(&pane, session)| {
                let overdue = session.agent.as_deref_mut()?.codex_fork_overdue(now);
                overdue.then_some(pane)
            })
            .collect();
        for pane in late {
            let mut events = Vec::new();
            if let Ok(agent) = self.agent_mut(pane) {
                agent.codex_abort(
                    "Codex did not confirm the fork in time; no prompt was sent.",
                    &mut events,
                );
            }
            self.agent_emit(pane, events);
        }
    }
}

fn select_rows<S: AsRef<str>>(
    session: &str,
    event: u64,
    edit: bool,
    mut page: impl FnMut(u64) -> Vec<(u64, S)>,
) -> Result<ForkHistory, String> {
    if event == 0 || event > MAX_EVENTS {
        return Err(UNAVAILABLE.into());
    }
    let mut after = 0;
    let mut bytes = 0;
    let mut events = Vec::new();
    let mut preceding_turn = None;
    let mut has_turn = false;
    let mut visible_turn = false;
    let mut editing = false;
    while after < MAX_EVENTS {
        let rows = page(after);
        if rows.is_empty() {
            break;
        }
        for (id, body) in rows {
            let body = body.as_ref();
            bytes += body.len();
            if id != after + 1 || id > MAX_EVENTS || bytes > MAX_BYTES {
                return Err(UNAVAILABLE.into());
            }
            after = id;
            let source: Value = serde_json::from_str(body).map_err(|_| UNAVAILABLE)?;
            let kind = source["kind"].as_str().unwrap_or_default();
            let starts_turn = matches!(kind, "user" | "room_user") && source["steer"] != true;
            if id == event && edit {
                if kind != "user"
                    || !starts_turn
                    || visible_turn
                    || (has_turn && preceding_turn.is_none())
                {
                    return Err(UNAVAILABLE.into());
                }
                editing = true;
            }
            if starts_turn {
                if visible_turn {
                    return Err(UNAVAILABLE.into());
                }
                visible_turn = true;
            }

            let ends_turn = kind == "turn_end" && visible_turn;
            let point = ends_turn.then(|| fork_point(&source, session)).flatten();
            if editing {
                if ends_turn {
                    point.ok_or(UNAVAILABLE)?;
                    return Ok(ForkHistory {
                        anchor: preceding_turn,
                        events,
                    });
                }
                continue;
            }

            // Only replay conversation text and turn boundaries. Approval,
            // queue, session and other control records belong to the source.
            if visible_turn && let Some(message) = display_event(&source, kind) {
                events.push(message);
            }
            if id == event {
                return Ok(ForkHistory {
                    anchor: Some(point.ok_or(UNAVAILABLE)?),
                    events,
                });
            }
            if kind == "turn_end" {
                // A failed or hidden turn between the last visible one and
                // an edit means we cannot reproduce that edit's boundary.
                preceding_turn = point;
                has_turn = true;
                visible_turn = false;
            }
        }
    }
    Err(UNAVAILABLE.into())
}

fn fork_point(source: &Value, session: &str) -> Option<CodexForkPoint> {
    if source["subtype"] != "completed" || source["is_error"] == true {
        return None;
    }
    let point: CodexForkPoint = serde_json::from_value(source["codex_turn"].clone()).ok()?;
    (point.thread == session && valid_session_id(&point.turn)).then_some(point)
}

fn display_event(source: &Value, kind: &str) -> Option<Value> {
    match kind {
        "user" | "room_user" | "text" => Some(json!({
            "kind": if kind == "room_user" { "user" } else { kind },
            "text": source["text"].as_str()?,
            "steer": source["steer"] == true,
        })),
        "turn_end" => Some(json!({
            "kind": kind,
            "subtype": source["subtype"],
            "is_error": source["is_error"] == true,
            "text": source["text"].as_str(),
        })),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end(thread: &str, turn: &str) -> Value {
        json!({"kind": "turn_end", "subtype": "completed", "codex_turn": {"thread": thread, "turn": turn}})
    }

    fn user(text: &str) -> Value {
        json!({"kind": "user", "text": text})
    }

    fn sample() -> Vec<Value> {
        vec![
            user("first"),
            json!({"kind": "permission", "request_id": "original"}),
            json!({"kind": "text", "text": "first reply"}),
            end("native", "turn-1"),
            user("second"),
            json!({"kind": "text", "text": "second reply"}),
            end("native", "turn-2"),
        ]
    }

    fn select_test(events: &[Value], event: u64, edit: bool) -> Result<ForkHistory, String> {
        select_rows("native", event, edit, |after| {
            events
                .iter()
                .enumerate()
                .skip(after as usize)
                .take(2)
                .map(|(index, body)| (index as u64 + 1, body.to_string()))
                .collect()
        })
    }

    #[test]
    fn fork_replays_only_the_selected_display_prefix() {
        let history = select_test(&sample(), 4, false).unwrap();
        assert_eq!(history.anchor.unwrap().turn, "turn-1");
        assert_eq!(history.events.len(), 3);
        assert_eq!(history.events[1]["text"], "first reply");
        assert!(history.events[2].get("codex_turn").is_none());
    }

    #[test]
    fn edit_uses_the_preceding_turn_or_starts_fresh_at_the_first_prompt() {
        let history = select_test(&sample(), 5, true).unwrap();
        assert_eq!(history.anchor.unwrap().turn, "turn-1");
        assert_eq!(history.events.len(), 3);
        let first = select_test(&sample(), 1, true).unwrap();
        assert!(first.anchor.is_none());
        assert!(first.events.is_empty());
    }

    #[test]
    fn reads_a_completed_turn_from_the_stored_agent() {
        use super::super::agent_panes::tests::Harness;

        let mut h = Harness::with_store("fork-stored-turn");
        let pane = h.new_codex(None);
        h.server.agent_prompt(pane, "stored first").unwrap();
        h.pump("first turn ended", |server| {
            server.panes[&pane].state == crate::proto::AgentState::Done
        });
        let event = h
            .events(pane)
            .into_iter()
            .find(|event| event["kind"] == "turn_end")
            .unwrap();
        let event_id = event["id"].as_u64().unwrap();
        let agent = h.server.panes[&pane].agent.as_ref().unwrap();
        let id = agent.id.clone();
        let session = agent.session_id.clone().unwrap();
        let store = h.server.store.as_mut().unwrap();
        let history = select(store, &id, &session, event_id, false).unwrap();
        assert_eq!(
            history.anchor.unwrap().turn,
            event["codex_turn"]["turn"].as_str().unwrap()
        );
        assert_eq!(history.events[0]["text"], "stored first");
        assert!(select(store, "another-agent", &session, event_id, false).is_err());
    }

    #[test]
    fn refuses_incomplete_foreign_and_ambiguous_boundaries() {
        let mut events = sample();
        assert!(select_test(&events, 3, false).is_err());
        assert!(select_test(&events[..6], 5, true).is_err());
        let overlap = [user("first"), user("queued"), end("native", "turn-1")];
        assert!(select_test(&overlap, 3, false).is_err());
        events[3] = end("other-thread", "turn-1");
        assert!(select_test(&events, 4, false).is_err());
        assert!(select_test(&events, 5, true).is_err());
        assert!(select_rows("native", 4, false, |_| vec![(2, events[1].to_string())]).is_err());
    }
}

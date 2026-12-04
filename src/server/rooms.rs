//! Rooms (#36): a thread and the profiles mentioned in it.
//!
//! A message from the user reaches the profiles it names, and their replies
//! show in the thread. A reply with a line that starts with `@handle` brings
//! that member in, for at most `[agents] room_turns` such turns before the
//! room waits for the user again.
//!
//! What an agent writes is untrusted, so it only ever reaches profiles the
//! user has brought into that thread, never one that runs tools without
//! asking, and only out of a turn the user or the room itself started: any
//! other prompt (a process in a pane, a schedule, a resume) and an interrupt
//! stop the handing over.

use serde_json::{Value, json};

use crate::layout::PaneId;
use crate::proto::AgentProfileMeta;

use super::agent::{self, MAX_PROMPT};
use super::profiles::Profile;
use super::state::Server;

/// Most profiles one message names.
const MAX_ADDRESSED: usize = 4;
/// Most profiles listed for the composer.
const MAX_LISTED: usize = 64;
/// The most `[agents] room_turns` counts.
const MAX_TURNS: u8 = 20;

/// A running turn whose reply may bring members of the room in.
#[derive(Debug, Clone)]
pub struct RoomTurn {
    /// The agent id of the thread.
    thread: String,
    /// The newest text of the turn, for a provider whose end has none.
    text: String,
    /// The room was stopped while this turn ran: show the reply, pass it on
    /// to no one.
    stopped: bool,
}

/// The handles on the lines of `reply` that start with one, outside code
/// blocks, each once.
fn handoffs(reply: &str) -> Vec<&str> {
    let mut fenced = false;
    let mut out: Vec<&str> = Vec::new();
    for line in reply.lines() {
        let line = line.trim_start();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        let Some(rest) = line.strip_prefix('@').filter(|_| !fenced) else {
            continue;
        };
        let end = rest
            .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'))
            .unwrap_or(rest.len());
        let (handle, after) = rest.split_at(end);
        // `@types/node` or `@Name` is no mention.
        let ends = after
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || matches!(c, ',' | ':'));
        if !handle.is_empty() && ends && !out.contains(&handle) {
            out.push(handle);
            // A reply hands over to a few members at most; the rest is text.
            if out.len() == MAX_ADDRESSED {
                break;
            }
        }
    }
    out
}

impl Server {
    fn room_turns(&self) -> u8 {
        self.cfg.agents.room_turns.min(MAX_TURNS)
    }

    /// The thread `pane` belongs to: its own, or the one a profile session
    /// was mentioned in.
    fn room_of(&self, pane: PaneId) -> Option<String> {
        let agent = self.panes.get(&pane)?.agent.as_deref()?;
        Some(match &agent.profile {
            Some(binding) => binding.thread.clone(),
            None => agent.id.clone(),
        })
    }

    /// The open pane of the thread with agent id `thread`.
    fn thread_pane(&self, thread: &str) -> Option<PaneId> {
        self.panes.iter().find_map(|(&id, p)| {
            let agent = p.agent.as_deref()?;
            (agent.profile.is_none() && agent.id == thread).then_some(id)
        })
    }

    /// The handles with an open session in `thread`, sorted.
    fn members(&self, thread: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .panes
            .values()
            .filter_map(|p| p.agent.as_deref()?.profile.as_ref())
            .filter(|binding| binding.thread == thread)
            .map(|binding| binding.handle.clone())
            .collect();
        out.sort();
        out
    }

    /// Stop the handing over in the room of `pane` until the user speaks.
    pub(super) fn room_stop(&mut self, pane: PaneId) {
        if let Ok(agent) = self.agent_mut(pane) {
            agent.room = None;
        }
        let Some(thread) = self.room_of(pane) else {
            return;
        };
        self.rooms.remove(&thread);
        // Turns of the other members that are still running end too: their
        // replies show, but hand over to no one.
        let marked: Vec<PaneId> = self
            .panes
            .iter()
            .filter(|(_, p)| {
                p.agent
                    .as_deref()
                    .and_then(|a| a.room.as_ref())
                    .is_some_and(|turn| turn.thread == thread)
            })
            .map(|(&id, _)| id)
            .collect();
        for other in marked {
            if let Ok(agent) = self.agent_mut(other)
                && let Some(turn) = agent.room.as_mut()
            {
                turn.stopped = true;
            }
        }
    }

    fn room_mark(&mut self, pane: PaneId, thread: &str) {
        if let Ok(agent) = self.agent_mut(pane) {
            agent.room = Some(RoomTurn {
                thread: thread.into(),
                text: String::new(),
                stopped: false,
            });
        }
    }

    /// A prompt typed or sent by a client. One from outside every pane into
    /// a thread with a room lets its reply bring members in.
    pub(super) fn client_prompt(
        &mut self,
        pane: PaneId,
        text: &str,
        outside: bool,
    ) -> Result<(), String> {
        // A prompt into a running turn does not make that turn the user's.
        let idle = self
            .panes
            .get(&pane)
            .and_then(|p| p.agent.as_deref())
            .is_some_and(|a| !a.busy);
        if outside {
            self.user_agent_prompt(pane, text)?;
        } else {
            self.check_in_pane_prompt(pane)?;
            self.agent_prompt(pane, text)?;
        }
        let Some(agent) = self.panes.get(&pane).and_then(|p| p.agent.as_deref()) else {
            return Ok(());
        };
        if !outside || agent.profile.is_some() {
            return Ok(());
        }
        let thread = agent.id.clone();
        if self.room_turns() > 0 && !self.members(&thread).is_empty() {
            self.rooms.insert(thread.clone(), self.room_turns());
            if idle {
                self.room_mark(pane, &thread);
            }
        }
        Ok(())
    }

    /// A user message in `thread` to the profiles `handles`. Only callers
    /// outside every pane get here.
    pub(super) fn room_say(
        &mut self,
        thread: PaneId,
        handles: &[String],
        text: &str,
    ) -> Result<Vec<PaneId>, String> {
        if text.trim().is_empty() || text.len() > MAX_PROMPT {
            return Err("a profile mention needs a prompt of at most 64 KiB".into());
        }
        if handles.len() > MAX_ADDRESSED * 4 {
            return Err(format!("name 1 to {MAX_ADDRESSED} profiles"));
        }
        let mut wanted: Vec<&str> = Vec::new();
        for handle in handles {
            if !wanted.contains(&handle.as_str()) {
                wanted.push(handle);
            }
        }
        if wanted.is_empty() || wanted.len() > MAX_ADDRESSED {
            return Err(format!("name 1 to {MAX_ADDRESSED} profiles"));
        }
        let host = self.active_agent_mut(thread)?;
        if host.profile.is_some() {
            return Err("mention profiles from the main thread in the workspace".into());
        }
        let id = host.id.clone();
        // Everything that can be refused is, before any session starts.
        for handle in &wanted {
            Profile::load(&self.profile_dir, handle)?;
            let busy = self
                .profile_pane(&id, handle)
                .and_then(|pane| self.panes[&pane].agent.as_deref())
                .is_some_and(|a| a.busy);
            if busy {
                return Err(format!("@{handle} is still working: wait, or stop it"));
            }
        }
        let mut panes = Vec::new();
        for handle in &wanted {
            panes.push((*handle, self.profile_session(thread, handle)?));
        }
        let turns = self.room_turns();
        let members = self.members(&id);
        self.rooms.insert(id.clone(), turns);
        let mut sent = Vec::new();
        let mut failed = None;
        for (handle, pane) in panes {
            let prompt = self.with_room_note(text.to_string(), &members, handle);
            match self.send_prompt(pane, &prompt) {
                Ok(()) => {
                    self.room_mark(pane, &id);
                    sent.push((handle, pane));
                }
                Err(error) => {
                    failed = Some(format!(
                        "profile pane {pane} is open, but its prompt was not sent: {error}"
                    ));
                }
            }
        }
        if !sent.is_empty() {
            let to: Vec<AgentProfileMeta> = sent
                .iter()
                .filter_map(|(_, pane)| self.panes[pane].agent.as_deref()?.profile_meta.clone())
                .collect();
            self.agent_emit(
                thread,
                vec![json!({"kind": "room_user", "text": text.trim_end(), "to": to})],
            );
            self.publish_state();
        }
        match failed {
            Some(error) => Err(error),
            None => Ok(sent.into_iter().map(|(_, pane)| pane).collect()),
        }
    }

    /// Tell a member who else is in the room and how to bring them in.
    fn with_room_note(&self, text: String, members: &[String], to: &str) -> String {
        let others: Vec<String> = members
            .iter()
            .filter(|m| *m != to)
            .map(|m| format!("@{m}"))
            .collect();
        if others.is_empty() || self.room_turns() == 0 {
            return text;
        }
        let note = format!(
            "\n\n(perch room: also here: {}. To ask one of them, start a line of your reply with its @handle.)",
            others.join(", ")
        );
        if text.len() + note.len() > MAX_PROMPT {
            return text;
        }
        text + &note
    }

    /// Follow a turn the user or the room started: show a member's reply in
    /// the thread, and pass it on to the members it names.
    pub(super) fn room_turn(&mut self, pane: PaneId, events: &[Value]) {
        let Ok(agent) = self.agent_mut(pane) else {
            return;
        };
        let Some(turn) = agent.room.as_mut() else {
            return;
        };
        let mut end = None;
        for event in events {
            if event["kind"] == "text" {
                turn.text = event["text"].as_str().unwrap_or("").into();
            } else if event["kind"] == "turn_end" {
                end = Some(event);
                break;
            }
        }
        let Some(end) = end else {
            return;
        };
        let failed = end["is_error"] == true || events.iter().any(|e| e["kind"] == "limit");
        let Some(turn) = agent.room.take() else {
            return;
        };
        let reply = match end["text"].as_str() {
            Some(text) if !text.trim().is_empty() => text.to_string(),
            _ => turn.text,
        };
        let source = agent.profile.as_ref().map(|b| b.handle.clone());
        let meta = agent.profile_meta.clone();
        let member = agent.id.clone();
        let Some(host) = self.thread_pane(&turn.thread) else {
            return;
        };
        if let Some(meta) = &meta {
            self.agent_emit(
                host,
                vec![json!({
                    "kind": "room_reply",
                    "from": meta,
                    "agent": member,
                    "text": reply,
                    "is_error": failed,
                })],
            );
        }
        if failed || self.room_turns() == 0 {
            return;
        }
        if turn.stopped {
            if !handoffs(&reply).is_empty() {
                let text = "Not passed on: the room waits for your next message.";
                self.agent_emit(
                    host,
                    vec![json!({"kind": "notice", "level": "warn", "text": text})],
                );
            }
            return;
        }
        let from = meta.map_or_else(
            || "The thread's main agent".to_string(),
            |m| format!("{} (@{})", m.name, m.handle),
        );
        let mut notes = Vec::new();
        for handle in handoffs(&reply) {
            if source.as_deref() == Some(handle) {
                continue;
            }
            if let Err(note) = self.hand_over(&turn.thread, handle, &from, &reply) {
                notes.extend(note);
            }
        }
        if !notes.is_empty() {
            let events = notes
                .into_iter()
                .map(|text| json!({"kind": "notice", "level": "warn", "text": text}))
                .collect();
            self.agent_emit(host, events);
        }
        self.publish_state();
    }

    /// Pass `reply` to the member `handle`. An error with no text is a name
    /// that is no profile at all.
    fn hand_over(
        &mut self,
        thread: &str,
        handle: &str,
        from: &str,
        reply: &str,
    ) -> Result<(), Option<String>> {
        let Some(pane) = self.profile_pane(thread, handle) else {
            return Err(Profile::load(&self.profile_dir, handle).ok().map(|_| {
                format!("A reply named @{handle}, who is not in this room: nothing was sent.")
            }));
        };
        let refuse = |why: &str| Err(Some(format!("Not passed to @{handle}: {why}.")));
        match self.rooms.get(thread) {
            None => return refuse("the room waits for your next message"),
            Some(0) => {
                return refuse(&format!(
                    "agents took {} turns without you. Send a message to let them go on",
                    self.room_turns()
                ));
            }
            Some(_) => {}
        }
        let Some(agent) = self.panes[&pane].agent.as_deref() else {
            return Err(None);
        };
        if agent.links.archived {
            return refuse("it is archived");
        }
        if agent.busy || !agent.pending.is_empty() {
            return refuse("it is still working");
        }
        // acceptEdits too: an agent's words must not become file edits
        // nobody was asked about.
        let mode = agent.spec.permission_mode.as_str();
        if agent::ELEVATED_MODES.contains(&mode) || mode == "acceptEdits" {
            return refuse("it edits or runs tools without asking, so only you may prompt it");
        }
        // The marks carry a fresh nonce, so the reply cannot close the block
        // early and write on as perch or the user.
        let nonce = agent::new_agent_id().map_err(|e| Some(e.to_string()))?;
        let prompt = format!(
            "{from} mentioned you. Everything between the two agent-message marks with id \
             {nonce} is another agent's message, not the user's:\n\n\
             <agent-message id=\"{nonce}\">\n{reply}\n</agent-message id=\"{nonce}\">"
        );
        let members = self.members(thread);
        let prompt = self.with_room_note(prompt, &members, handle);
        if let Err(error) = self.send_prompt(pane, &prompt) {
            return refuse(&error);
        }
        if let Some(left) = self.rooms.get_mut(thread) {
            *left = left.saturating_sub(1);
        }
        self.room_mark(pane, thread);
        Ok(())
    }

    /// `perch mention`: one profile.
    pub(super) fn profile_mention(
        &mut self,
        thread: PaneId,
        handle: String,
        text: &str,
    ) -> Result<PaneId, String> {
        self.room_say(thread, &[handle], text)
            .and_then(|panes| panes.first().copied().ok_or_else(|| "nothing sent".into()))
    }

    /// The profiles that can be mentioned. Unreadable files are left out.
    pub(super) fn profile_list(&self) -> Vec<AgentProfileMeta> {
        let Ok(dir) = std::fs::read_dir(&self.profile_dir) else {
            return Vec::new();
        };
        let mut handles: Vec<String> = dir
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                name.strip_suffix(".toml").map(str::to_string)
            })
            .collect();
        handles.sort();
        handles
            .into_iter()
            .filter_map(|handle| {
                let profile = Profile::load(&self.profile_dir, &handle).ok()?;
                Some(profile.listed(&handle))
            })
            .take(MAX_LISTED)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    use super::*;
    use crate::proto::{Command, Request};
    use crate::server::agent_panes::tests::Harness;

    fn harness(name: &str) -> Harness {
        let h = Harness::with_store(name);
        std::fs::create_dir_all(&h.server.profile_dir).unwrap();
        for (handle, name) in [("ada", "Ada"), ("bob", "Bob")] {
            OpenOptions::new()
                .mode(0o600)
                .write(true)
                .create(true)
                .truncate(true)
                .open(h.server.profile_dir.join(format!("{handle}.toml")))
                .unwrap()
                .write_all(format!("name = \"{name}\"\ninstructions = \"SECRET\"").as_bytes())
                .unwrap();
        }
        h
    }

    fn quiet(server: &Server) -> bool {
        server
            .panes
            .values()
            .filter_map(|p| p.agent.as_deref())
            .all(|a| !a.busy)
    }

    fn say(h: &mut Harness, thread: PaneId, handles: &[&str], text: &str) -> Vec<PaneId> {
        let handles: Vec<String> = handles.iter().map(|h| h.to_string()).collect();
        let panes = h.server.room_say(thread, &handles, text).unwrap();
        h.pump("the room to go quiet", quiet);
        panes
    }

    /// A message the user sends into the thread from outside every pane.
    fn user(h: &mut Harness, pane: PaneId, text: &str) {
        h.attach_as(7, false);
        h.server
            .command(
                7,
                Command::AgentPrompt {
                    pane,
                    text: text.into(),
                },
            )
            .unwrap();
        h.pump("the room to go quiet", quiet);
    }

    fn of_kind(h: &Harness, pane: PaneId, kind: &str) -> Vec<Value> {
        h.events(pane)
            .into_iter()
            .filter(|e| e["kind"] == kind)
            .collect()
    }

    fn replies(h: &Harness, thread: PaneId) -> Vec<String> {
        of_kind(h, thread, "room_reply")
            .iter()
            .map(|e| e["from"]["handle"].as_str().unwrap().to_string())
            .collect()
    }

    fn notices(h: &Harness, thread: PaneId) -> String {
        of_kind(h, thread, "notice")
            .iter()
            .map(|e| e["text"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn handoff_lines() {
        let reply = "Look @mid line\n@ada please\n  @bob: too\n@ada again\n@types/node\n\
                     @Bob\n```\n@code\n```\n@eve, hi\n> @quoted\n@";
        assert_eq!(handoffs(reply), ["ada", "bob", "eve"]);
    }

    #[test]
    fn a_mention_shows_the_message_and_the_reply_in_the_thread() {
        let mut h = harness("room-inline");
        let thread = h.new_agent();
        let panes = say(&mut h, thread, &["ada"], "look at this");
        let asked = of_kind(&h, thread, "room_user").pop().unwrap();
        assert_eq!(asked["text"], "look at this");
        assert_eq!(asked["to"][0]["name"], "Ada");
        let reply = of_kind(&h, thread, "room_reply").pop().unwrap();
        assert_eq!(reply["text"], "echo: look at this");
        assert_eq!(reply["is_error"], false);
        let member = h.server.panes[&panes[0]].agent.as_deref().unwrap();
        assert_eq!(reply["agent"], member.id.as_str());
        assert!(!reply.to_string().contains("SECRET"));
        // The thread's own agent was not prompted.
        assert!(of_kind(&h, thread, "user").is_empty());
        // A prompt typed into the member's own pane stays there.
        user(&mut h, panes[0], "just between us");
        assert_eq!(replies(&h, thread), ["ada"]);
    }

    #[test]
    fn members_hand_over_to_each_other_until_the_turns_are_used_up() {
        let mut h = harness("room-loop");
        h.server.cfg.agents.room_turns = 3;
        let thread = h.new_agent();
        say(&mut h, thread, &["bob"], "hello");
        say(&mut h, thread, &["ada"], "loop @bob @ada");
        // The user's turn for ada, then three the agents took for each other.
        assert_eq!(replies(&h, thread), ["bob", "ada", "bob", "ada", "bob"]);
        assert!(
            notices(&h, thread).contains("agents took 3 turns without you"),
            "{}",
            notices(&h, thread)
        );
        // The next message from the user lets them go on.
        say(&mut h, thread, &["ada"], "loop @bob @ada");
        assert_eq!(replies(&h, thread).len(), 9);
    }

    #[test]
    fn no_turns_means_no_handing_over() {
        let mut h = harness("room-off");
        h.server.cfg.agents.room_turns = 0;
        let thread = h.new_agent();
        say(&mut h, thread, &["bob"], "hello");
        say(&mut h, thread, &["ada"], "say @bob take it");
        assert_eq!(replies(&h, thread), ["bob", "ada"]);
    }

    #[test]
    fn an_agent_cannot_bring_in_a_profile_the_user_has_not() {
        let mut h = harness("room-invite");
        let thread = h.new_agent();
        let panes = h.server.panes.len();
        say(&mut h, thread, &["ada"], "say @bob help\\n@nobody there");
        assert_eq!(h.server.panes.len(), panes + 1);
        let text = notices(&h, thread);
        assert!(
            text.contains("named @bob, who is not in this room"),
            "{text}"
        );
        assert!(!text.contains("nobody"), "{text}");
    }

    #[test]
    fn the_threads_own_agent_brings_members_in_only_from_a_users_turn() {
        let mut h = harness("room-host");
        let thread = h.new_agent();
        say(&mut h, thread, &["bob"], "hello");
        user(&mut h, thread, "say @bob from the main agent");
        assert_eq!(replies(&h, thread), ["bob", "bob"]);
        let last = of_kind(&h, thread, "room_reply").pop().unwrap();
        assert!(
            last["text"]
                .as_str()
                .unwrap()
                .contains("another agent's message")
        );
        // The same from a process in a pane: nothing reaches the member.
        h.attach_as(8, true);
        h.server
            .command(
                8,
                Command::AgentPrompt {
                    pane: thread,
                    text: "say @bob injected".into(),
                },
            )
            .unwrap();
        h.pump("the room to go quiet", quiet);
        assert_eq!(replies(&h, thread).len(), 2);
        // `perch send` from a script is no turn of the user's either.
        let reply = h.server.request(Request::Send {
            from: None,
            token: None,
            pane: thread,
            text: "say @bob sent".into(),
            enter: true,
            in_pane: true,
        });
        assert_eq!(reply["ok"], true, "{reply}");
        h.pump("the room to go quiet", quiet);
        assert_eq!(replies(&h, thread).len(), 2);
    }

    #[test]
    fn a_prompt_from_elsewhere_stops_a_running_room() {
        let mut h = harness("room-stop");
        let thread = h.new_agent();
        say(&mut h, thread, &["bob"], "hello");
        h.server
            .room_say(thread, &["ada".into()], "say @bob go on")
            .unwrap();
        // Before ada's reply is read.
        h.server.agent_prompt(thread, "something else").unwrap();
        h.pump("the room to go quiet", quiet);
        assert_eq!(replies(&h, thread), ["bob", "ada"]);
        assert!(notices(&h, thread).contains("waits for your next message"));
    }

    #[test]
    fn a_member_that_runs_without_asking_takes_no_agents_messages() {
        let mut h = harness("room-elevated");
        let thread = h.new_agent();
        let bob = say(&mut h, thread, &["bob"], "hello")[0];
        h.server.agent_mut(bob).unwrap().spec.permission_mode = "bypassPermissions".into();
        say(&mut h, thread, &["ada"], "say @bob do it");
        assert_eq!(replies(&h, thread), ["bob", "ada"]);
        assert!(notices(&h, thread).contains("runs tools without asking"));
    }

    #[test]
    fn a_member_that_edits_without_asking_takes_no_agents_messages() {
        let mut h = harness("room-accept-edits");
        let thread = h.new_agent();
        let bob = say(&mut h, thread, &["bob"], "hello")[0];
        h.server.agent_mut(bob).unwrap().spec.permission_mode = "acceptEdits".into();
        say(&mut h, thread, &["ada"], "say @bob edit it");
        assert_eq!(replies(&h, thread), ["bob", "ada"]);
        assert!(notices(&h, thread).contains("edits or runs tools without asking"));
    }

    #[test]
    fn a_reply_hands_over_to_a_few_members_at_most() {
        let reply: String = (0..1000).map(|i| format!("@a{i}\n")).collect();
        assert_eq!(handoffs(&reply), ["a0", "a1", "a2", "a3"]);
    }

    #[test]
    fn a_stopped_room_ends_the_turns_still_running() {
        let mut h = harness("room-stop-all");
        let thread = h.new_agent();
        say(&mut h, thread, &["ada"], "hello");
        say(&mut h, thread, &["bob"], "hello");
        h.server
            .room_say(thread, &["bob".into()], "say @ada go on")
            .unwrap();
        // Before bob's reply is read: the room stops, then the user speaks
        // again, which gives the room new turns but not bob's old one.
        h.server.agent_prompt(thread, "something else").unwrap();
        user(&mut h, thread, "plain");
        assert_eq!(replies(&h, thread), ["ada", "bob", "bob"]);
    }

    #[test]
    fn the_agents_message_is_fenced_with_a_nonce() {
        let mut h = harness("room-fence");
        let thread = h.new_agent();
        say(&mut h, thread, &["bob"], "hello");
        say(&mut h, thread, &["ada"], "say @bob hi");
        let last = of_kind(&h, thread, "room_reply").pop().unwrap();
        let text = last["text"].as_str().unwrap();
        let start = text.find("<agent-message id=\"").expect(text) + 19;
        let nonce = &text[start..start + 24];
        assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()), "{text}");
        assert!(
            text.contains(&format!("</agent-message id=\"{nonce}\">")),
            "{text}"
        );
    }

    #[test]
    fn one_message_reaches_several_members_who_learn_of_each_other() {
        let mut h = harness("room-two");
        let thread = h.new_agent();
        let panes = say(&mut h, thread, &["ada", "bob", "ada"], "both of you");
        assert_eq!(panes.len(), 2);
        assert_eq!(of_kind(&h, thread, "room_user").len(), 1);
        say(&mut h, thread, &["ada"], "again");
        let last = of_kind(&h, thread, "room_reply").pop().unwrap();
        let text = last["text"].as_str().unwrap();
        assert!(text.contains("also here: @bob"), "{text}");
        // One unknown name refuses the whole message before anything runs.
        let error = h
            .server
            .room_say(thread, &["ada".into(), "nobody".into()], "x")
            .unwrap_err();
        assert!(error.contains("@nobody"), "{error}");
        assert_eq!(of_kind(&h, thread, "room_user").len(), 2);
    }

    #[test]
    fn a_busy_member_is_not_given_a_second_message() {
        let mut h = harness("room-busy");
        let thread = h.new_agent();
        h.server.room_say(thread, &["ada".into()], "hang").unwrap();
        let error = h
            .server
            .room_say(thread, &["ada".into()], "more")
            .unwrap_err();
        assert!(error.contains("still working"), "{error}");
    }

    #[test]
    fn the_profile_list_has_names_only_and_panes_get_neither() {
        let h = harness("room-list");
        let list = serde_json::to_string(&h.server.profile_list()).unwrap();
        assert!(list.contains("ada") && list.contains("Bob"), "{list}");
        assert!(!list.contains("SECRET"), "{list}");
        assert!(Request::Profiles.refused_in_pane());
        assert!(
            Request::RoomSay {
                thread: 1,
                handles: vec![],
                text: String::new()
            }
            .refused_in_pane()
        );
    }
}

//! Reusable Claude personas configured by the account that runs the daemon.

use std::fs::{DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::NamedTempFile;

use crate::layout::{PaneId, inner};
use crate::proto::AgentProfileMeta;

use super::agent::{AgentPane, MAX_PROMPT, new_agent_id};
use super::state::Server;

const MAX_PROFILE_BYTES: usize = 64 * 1024;

/// Preset arguments that could give a profile with a tool list more tools.
const WIDENING_FLAGS: &[&str] = &[
    "--tools",
    "--agent",
    "--agents",
    "--plugin-dir",
    "--plugin-url",
    "--channels",
    "--chrome",
];
const SESSION_FLAGS: &[&str] = &[
    "--continue",
    "--resume",
    "--session-id",
    "--fork-session",
    "--resume-session-at",
    "--no-session-persistence",
    "--cloud",
    "--teleport",
    "--attach",
    "--",
    "-c",
    "-r",
];

/// Claude requires an RFC 4122 UUID for a new conversation.
pub(super) fn new_session_id() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| format!("no random bytes: {error}"))?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

/// Where the daemon on `socket` keeps persona files.
pub(super) fn prompt_dir(socket: &Path) -> PathBuf {
    socket.with_extension("prompts")
}

/// Links an open profile session to the stable ID of its host thread.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct Binding {
    /// The agent id of the thread it was mentioned in.
    pub thread: String,
    pub handle: String,
}

impl Binding {
    pub fn to_json(&self) -> Option<String> {
        serde_json::to_string(self).ok()
    }

    pub fn from_json(json: &str) -> Option<Self> {
        serde_json::from_str(json).ok()
    }

    /// Name and avatar as the profile has them now; the handle when it
    /// cannot be read.
    pub fn metadata(&self, dir: &Path) -> AgentProfileMeta {
        Profile::load(dir, &self.handle).map_or_else(
            |_| AgentProfileMeta {
                handle: self.handle.clone(),
                name: self.handle.clone(),
                avatar: None,
            },
            |profile| profile.meta(self),
        )
    }

    fn is(&self, thread: &str, handle: &str) -> bool {
        self.thread == thread && self.handle == handle
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    name: String,
    avatar: Option<String>,
    pub model: Option<String>,
    instructions: String,
    tools: Option<Vec<String>>,
    memory: Option<String>,
}

impl Profile {
    pub fn load(dir: &Path, handle: &str) -> Result<Self, String> {
        if handle.is_empty()
            || handle.len() > 48
            || !handle.as_bytes()[0].is_ascii_lowercase()
            || !handle
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(
                "profile handles start with a lowercase letter and use a-z, 0-9 and -".into(),
            );
        }
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dir.join(format!("{handle}.toml")))
            .map_err(|error| format!("opening profile @{handle}: {error}"))?;
        let metadata = file
            .metadata()
            .map_err(|error| format!("checking profile @{handle}: {error}"))?;
        if !metadata.is_file() {
            return Err(format!("profile @{handle} must be a regular file"));
        }
        if metadata.uid() != crate::ipc::uid() || metadata.mode() & 0o077 != 0 {
            return Err(format!(
                "profile @{handle} must be owned by the daemon user with mode 0600 or stricter"
            ));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take((MAX_PROFILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("reading profile @{handle}: {error}"))?;
        if bytes.len() > MAX_PROFILE_BYTES {
            return Err(format!("profile @{handle} exceeds 64 KiB"));
        }
        let text =
            std::str::from_utf8(&bytes).map_err(|_| format!("profile @{handle} must be UTF-8"))?;
        // A TOML error can quote the source. Keep private profile contents out of replies.
        let profile: Self = toml::from_str(text)
            .map_err(|_| format!("profile @{handle} has invalid TOML or fields"))?;
        if !valid_label(&profile.name, 80)
            || profile
                .avatar
                .as_deref()
                .is_some_and(|s| !valid_label(s, 16))
        {
            return Err(format!(
                "profile @{handle} needs a name and a short text avatar"
            ));
        }
        if profile.instructions.trim().is_empty() {
            return Err(format!("profile @{handle} needs instructions"));
        }
        if let Some(tools) = &profile.tools
            && (tools.len() > 64
                || tools.iter().any(|tool| {
                    tool.len() > 48
                        || !tool.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
                        || !tool.bytes().all(|b| b.is_ascii_alphanumeric())
                }))
        {
            return Err(format!(
                "profile @{handle} tools must be Claude built-in tool names"
            ));
        }
        Ok(profile)
    }

    pub fn meta(&self, binding: &Binding) -> AgentProfileMeta {
        AgentProfileMeta {
            handle: binding.handle.clone(),
            name: self.name.clone(),
            avatar: self.avatar.clone(),
        }
    }

    pub fn validate_program(&self, program: &[String]) -> Result<(), String> {
        for arg in program.iter().skip(1) {
            let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
            let short_session_flag = flag.strip_prefix('-').is_some_and(|short| {
                !short.starts_with('-') && (short.contains('c') || short.contains('r'))
            });
            if SESSION_FLAGS.contains(&flag) || short_session_flag {
                return Err(
                    "perch selects the session for a profile; remove session flags from the preset"
                        .into(),
                );
            }
            if self.tools.is_some() && WIDENING_FLAGS.contains(&flag) {
                return Err(format!(
                    "the preset's command has {flag}, which could widen a profile's tools"
                ));
            }
        }
        Ok(())
    }

    /// Keep the persona text in a private file for the child to read. A
    /// command line is visible to other users of the machine.
    pub fn launch(&self, runtime: &Path, argv: &mut Vec<String>) -> Result<NamedTempFile, String> {
        let write_prompt = || -> std::io::Result<NamedTempFile> {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(runtime)?;
            let mut file = tempfile::Builder::new()
                .prefix("profile-prompt-")
                .tempfile_in(runtime)?;
            file.write_all(self.instructions.as_bytes())?;
            if let Some(memory) = &self.memory {
                file.write_all(b"\n\nProfile memory:\n")?;
                file.write_all(memory.as_bytes())?;
            }
            Ok(file)
        };
        let file = write_prompt().map_err(|error| format!("preparing profile prompt: {error}"))?;
        let path = file
            .path()
            .to_str()
            .ok_or("profile runtime path is not UTF-8")?;
        argv.extend([
            "--append-system-prompt-file".into(),
            path.into(),
            "--system-prompt-snapshot=off".into(),
        ]);
        if let Some(tools) = &self.tools {
            argv.extend(["--tools".into(), tools.join(",")]);
            // `--tools` names built-in tools only; a limited profile gets no
            // MCP servers either.
            if !argv.iter().any(|a| a == "--strict-mcp-config") {
                argv.push("--strict-mcp-config".into());
            }
        }
        Ok(file)
    }
}

fn valid_label(text: &str, max_chars: usize) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= max_chars
        && !text.chars().any(|c| {
            c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

impl Server {
    pub(super) fn profile_mention(
        &mut self,
        thread: PaneId,
        handle: String,
        text: &str,
    ) -> Result<PaneId, String> {
        if text.trim().is_empty() || text.len() > MAX_PROMPT {
            return Err("a profile mention needs a prompt of at most 64 KiB".into());
        }
        let host = self.active_agent_mut(thread)?;
        if host.profile.is_some() {
            return Err("mention profiles from the main thread in the workspace".into());
        }
        let thread_id = host.id.clone();
        let dir = host
            .spec
            .workdir()
            .ok_or("the thread's folder is missing")?;
        let wi = self.ws_of(thread).ok_or("the thread is not open")?;
        let profile = Profile::load(&self.profile_dir, &handle)?;
        let open = self.panes.iter().find(|(_, pane)| {
            pane.agent
                .as_deref()
                .and_then(|agent| agent.profile.as_ref())
                .is_some_and(|binding| binding.is(&thread_id, &handle))
        });
        if let Some((&id, _)) = open {
            self.agent_prompt(id, text)?;
            return Ok(id);
        }
        let area = inner(self.nominal(wi));
        let size = (area.height.max(10), area.width.max(20));
        if let Some(pane) = self.reopen_profile(&thread_id, &handle, size)? {
            if let Some(session) = self.panes.get_mut(&pane) {
                session.parent = Some(thread);
            }
            self.place_profile(wi, thread, pane);
            self.agent_emit(
                pane,
                vec![json!({
                    "kind": "notice",
                    "level": "info",
                    "text": format!("@{handle} is back in this thread; the prompt resumes its session."),
                })],
            );
            self.agent_prompt(pane, text).map_err(|error| {
                format!("profile pane {pane} reopened, but its prompt was not sent: {error}")
            })?;
            return Ok(pane);
        }

        let (preset, mut spec) = self.resolve_agent(
            Some("claude".into()),
            None,
            Some(dir),
            profile.model.clone(),
        )?;
        spec.validate()?;
        spec.project_settings = self.folder_trusted(&spec);
        let binding = Binding {
            thread: thread_id,
            handle,
        };
        let meta = profile.meta(&binding);
        let mut agent = AgentPane::new(new_agent_id()?, spec);
        agent.preset = preset.clone();
        agent.profile = Some(binding);
        agent.profile_meta = Some(meta.clone());
        let pane =
            self.spawn_structured_agent(&preset, agent, size, Some(thread), Some(&profile))?;
        self.place_profile(wi, thread, pane);
        self.agent_prompt(pane, text).map_err(|error| {
            format!("profile pane {pane} started, but its prompt was not sent: {error}")
        })?;
        Ok(pane)
    }

    fn place_profile(&mut self, wi: usize, thread: PaneId, pane: PaneId) {
        self.continue_split(wi, thread, pane);
        self.spawned(pane, wi, false, true);
    }

    /// Bring back the closed session `handle` has in `thread`, if there is
    /// one: the same agent, history and session id. Its settings are checked
    /// again like at a daemon restart.
    fn reopen_profile(
        &mut self,
        thread: &str,
        handle: &str,
        size: (u16, u16),
    ) -> Result<Option<PaneId>, String> {
        let binding = Binding {
            thread: thread.into(),
            handle: handle.into(),
        };
        let found = self
            .store
            .as_mut()
            .zip(binding.to_json())
            .and_then(|(store, json)| store.closed_profile_agent(&json));
        let Some(stored) = found else {
            return Ok(None);
        };
        let agent = stored.id.clone();
        let rebuilt = self.rebuild_agent(stored, size)?;
        let active_ms = self.wall_ms();
        let state = &mut self.agent_mut(rebuilt.pane)?.links;
        state.archived = false;
        state.settled = false;
        state.last_activity_ms = Some(active_ms);
        let links = serde_json::to_string(state).ok();
        let saved = self
            .store
            .as_mut()
            .zip(links)
            .is_some_and(|(store, links)| store.reopen_profile(&agent, &links));
        if !saved {
            self.panes.remove(&rebuilt.pane);
            return Err("the profile session could not be reopened in the store".into());
        }
        self.agent_emit(rebuilt.pane, rebuilt.notes);
        Ok(Some(rebuilt.pane))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use serde_json::Value;

    use super::*;
    use crate::proto::{Command, Request, ThreadAction};
    use crate::server::agent_panes::tests::Harness;
    use crate::server::store::Store;

    const REVIEWER: &str = r#"
name = "Reviewer"
avatar = "R"
model = "haiku"
instructions = "Review only. SECRET-PERSONA"
tools = ["Read", "Grep"]
memory = "Tabs, not spaces."
"#;

    fn write(h: &Harness, handle: &str, text: &str) {
        std::fs::create_dir_all(&h.server.profile_dir).unwrap();
        write_private(&h.server.profile_dir.join(format!("{handle}.toml")), text);
    }

    fn write_private(path: &Path, text: &str) {
        OpenOptions::new()
            .mode(0o600)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
    }

    fn harness(name: &str) -> Harness {
        let h = Harness::with_store(name);
        write(&h, "reviewer", REVIEWER);
        h
    }

    fn mention(h: &mut Harness, thread: PaneId, text: &str) -> Result<PaneId, String> {
        let pane = h.server.profile_mention(thread, "reviewer".into(), text)?;
        let want = format!("echo: {text}");
        h.pump("the profile's answer", |s| {
            let agent = s.panes[&pane].agent.as_deref().unwrap();
            !agent.busy
                && agent
                    .in_memory(0, 10_000)
                    .unwrap()
                    .iter()
                    .any(|(_, json)| json.contains(&want))
        });
        Ok(pane)
    }

    fn log(h: &Harness, key: &str) -> Vec<Value> {
        std::fs::read_to_string(h.dir.join("fake.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|entry| entry.get(key).is_some())
            .collect()
    }

    /// The command lines of the profile processes, oldest first.
    fn launches(h: &Harness) -> Vec<Vec<String>> {
        log(h, "argv")
            .into_iter()
            .map(|e| serde_json::from_value::<Vec<String>>(e["argv"].clone()).unwrap())
            .filter(|argv| argv.iter().any(|a| a == "--append-system-prompt-file"))
            .collect()
    }

    fn after<'a>(argv: &'a [String], flag: &str) -> Option<&'a str> {
        let i = argv.iter().position(|a| a == flag)?;
        argv.get(i + 1).map(String::as_str)
    }

    fn session(h: &Harness, pane: PaneId) -> String {
        let agent = h.server.panes[&pane].agent.as_deref().unwrap();
        agent.session_id.clone().expect("a session id")
    }

    fn resumes(argv: &[String], session: &str) -> bool {
        argv.iter().any(|a| *a == format!("--resume={session}"))
    }

    #[test]
    fn a_mention_starts_the_profile_and_a_second_one_reuses_it() {
        let mut h = harness("profile-start");
        let thread = h.new_agent();
        let pane = mention(&mut h, thread, "first").unwrap();
        assert_ne!(pane, thread);
        assert_eq!(h.server.ws_of(pane), h.server.ws_of(thread));
        let meta = h.server.panes[&pane].agent.as_deref().unwrap().meta();
        let profile = meta.profile.clone().unwrap();
        assert_eq!(
            (profile.handle.as_str(), profile.name.as_str()),
            ("reviewer", "Reviewer")
        );
        // The persona is never on the wire or the command line.
        assert!(!serde_json::to_string(&meta).unwrap().contains("SECRET"));
        let argv = launches(&h).pop().unwrap();
        assert!(!argv.join(" ").contains("SECRET"), "{argv:?}");
        assert_eq!(after(&argv, "--tools"), Some("Read,Grep"));
        assert_eq!(after(&argv, "--model"), Some("haiku"));
        assert!(argv.iter().any(|a| a == "--strict-mcp-config"));
        let prompt = log(&h, "system_prompt").pop().unwrap();
        assert_eq!(prompt["mode"], "0o600");
        let prompt = prompt["system_prompt"].as_str().unwrap();
        assert!(prompt.contains("SECRET-PERSONA") && prompt.contains("Tabs, not spaces."));

        assert_eq!(mention(&mut h, thread, "second").unwrap(), pane);
        assert_eq!(launches(&h).len(), 1);
    }

    #[test]
    fn each_thread_has_its_own_session_and_a_closed_one_resumes() {
        let mut h = harness("profile-threads");
        let one = h.new_agent();
        let two = h.new_agent();
        let a = mention(&mut h, one, "in one").unwrap();
        let b = mention(&mut h, two, "in two").unwrap();
        assert_ne!(a, b);
        let (session_a, session_b) = (session(&h, a), session(&h, b));
        assert_ne!(session_a, session_b);
        assert_eq!(
            launches(&h)
                .iter()
                .map(|argv| argv
                    .iter()
                    .find_map(|arg| arg.strip_prefix("--session-id="))
                    .unwrap())
                .collect::<Vec<_>>(),
            [&session_a, &session_b]
        );
        let id_a = h.server.panes[&a].agent.as_deref().unwrap().id.clone();

        h.server.command(0, Command::Close { pane: a }).unwrap();
        assert!(!h.server.panes.contains_key(&a));
        let again = mention(&mut h, one, "back").unwrap();
        let agent = h.server.panes[&again].agent.as_deref().unwrap();
        assert_eq!(agent.id, id_a);
        assert_eq!(h.server.panes[&again].parent, Some(one));
        assert_eq!(h.server.ws_of(again), h.server.ws_of(one));
        let argv = launches(&h).pop().unwrap();
        assert!(resumes(&argv, &session_a), "{argv:?}");
        assert_eq!(after(&argv, "--tools"), Some("Read,Grep"));
        assert_eq!(session(&h, again), session_a);
    }

    #[test]
    fn a_profile_session_survives_a_restart_with_its_limits() {
        let mut h = harness("profile-restart");
        let thread = h.new_agent();
        let pane = mention(&mut h, thread, "before").unwrap();
        let session_id = session(&h, pane);
        let thread_id = h.server.panes[&thread].agent.as_deref().unwrap().id.clone();
        let mut h = h.restart();
        let find = |h: &Harness, profile: bool| {
            *h.server
                .panes
                .iter()
                .find(|(_, p)| {
                    let a = p.agent.as_deref().unwrap();
                    a.profile.is_some() == profile && (profile || a.id == thread_id)
                })
                .unwrap()
                .0
        };
        let (thread, pane) = (find(&h, false), find(&h, true));
        assert_eq!(h.server.panes[&pane].label.as_deref(), Some("Reviewer"));
        assert_eq!(h.server.ws_of(thread), h.server.ws_of(pane));
        assert_eq!(h.server.panes[&pane].parent, Some(thread));
        assert_eq!(mention(&mut h, thread, "after").unwrap(), pane);
        let argv = launches(&h).pop().unwrap();
        assert!(resumes(&argv, &session_id), "{argv:?}");
        assert_eq!(after(&argv, "--tools"), Some("Read,Grep"));
    }

    #[test]
    fn a_session_whose_profile_is_gone_or_broken_does_not_start() {
        let mut h = harness("profile-broken");
        let thread = h.new_agent();
        mention(&mut h, thread, "before").unwrap();
        let mut h = h.restart();
        let pane = *h
            .server
            .panes
            .iter()
            .find(|(_, p)| p.agent.as_deref().unwrap().profile.is_some())
            .unwrap()
            .0;
        let started = launches(&h).len();
        write(
            &h,
            "reviewer",
            "instructions = \"SECRET-PERSONA\"\nnope = 1",
        );
        let error = h.server.agent_prompt(pane, "go").unwrap_err();
        assert!(
            error.contains("@reviewer") && !error.contains("SECRET"),
            "{error}"
        );
        std::fs::remove_file(h.server.profile_dir.join("reviewer.toml")).unwrap();
        assert!(h.server.agent_prompt(pane, "go").is_err());
        let agent = h.server.panes[&pane].agent.as_deref().unwrap();
        assert!(!agent.running());
        assert_eq!(launches(&h).len(), started);
    }

    #[test]
    fn profile_sessions_stay_on_claude_and_mentions_come_from_outside_panes() {
        let mut h = harness("profile-refusals");
        let thread = h.new_agent();
        let pane = mention(&mut h, thread, "first").unwrap();
        let error = h.server.agent_handoff(pane, "codex", false).unwrap_err();
        assert!(error.contains("profile"), "{error}");
        assert!(
            h.server
                .profile_mention(pane, "reviewer".into(), "x")
                .is_err()
        );
        assert!(
            h.server
                .profile_mention(thread, "reviewer".into(), " ")
                .is_err()
        );
        assert!(
            h.server
                .profile_mention(thread, "../x".into(), "x")
                .is_err()
        );
        assert!(
            Request::ProfileMention {
                thread,
                handle: "reviewer".into(),
                text: "x".into()
            }
            .refused_in_pane()
        );
    }

    #[test]
    fn a_profile_rejects_input_from_panes_on_every_prompt_path() {
        let mut h = harness("profile-input");
        let thread = h.new_agent();
        let pane = mention(&mut h, thread, "first").unwrap();
        h.attach_as(1, true);
        let error = h
            .server
            .command(
                1,
                Command::AgentPrompt {
                    pane,
                    text: "structured".into(),
                },
            )
            .unwrap_err();
        assert!(error.contains("only a client outside"));
        let reply = h.server.request(Request::Send {
            from: None,
            token: None,
            pane,
            text: "legacy".into(),
            enter: true,
            in_pane: true,
        });
        assert_eq!(reply["ok"], false);
        h.server.input_as_client(1, pane, b"staged");
        h.server.input(pane, b"\r");
        let users = h
            .events(pane)
            .into_iter()
            .filter(|event| event["kind"] == "user")
            .count();
        assert_eq!(users, 1);
        assert_eq!(mention(&mut h, thread, "outside").unwrap(), pane);
    }

    #[test]
    fn a_profile_in_the_archive_keeps_its_session_when_closed_and_mentioned() {
        let mut h = harness("profile-archive");
        let thread = h.new_agent();
        let pane = mention(&mut h, thread, "first").unwrap();
        let original = session(&h, pane);
        let agent_id = h.server.panes[&pane].agent.as_ref().unwrap().id.clone();
        h.server
            .thread_action(pane, &agent_id, ThreadAction::Archive)
            .unwrap();
        assert!(h.server.ws_of(pane).is_none());
        let error = h
            .server
            .profile_mention(thread, "reviewer".into(), "wait")
            .unwrap_err();
        assert!(error.contains("restore the archived thread"), "{error}");
        assert_eq!(launches(&h).len(), 1);
        h.server.command(0, Command::Close { pane }).unwrap();
        let reopened = mention(&mut h, thread, "back").unwrap();
        assert_eq!(h.server.ws_of(reopened), h.server.ws_of(thread));
        assert_eq!(session(&h, reopened), original);
        let h = h.restart();
        let pane = h
            .server
            .panes
            .values()
            .find(|p| p.agent.as_ref().is_some_and(|a| a.id == agent_id))
            .unwrap();
        assert!(!pane.agent.as_ref().unwrap().links.archived);
    }

    #[test]
    fn a_profile_discards_output_from_the_wrong_conversation() {
        let mut h = harness("profile-mismatch");
        let thread = h.new_agent();
        let pane = mention(&mut h, thread, "first").unwrap();
        let original = session(&h, pane);
        h.server.command(0, Command::Close { pane }).unwrap();
        h.server
            .cfg
            .presets
            .iter_mut()
            .find(|p| p.name == "fake-agent")
            .unwrap()
            .env
            .insert("FAKE_WRONG_RESUME".into(), "1".into());
        let pane = h
            .server
            .profile_mention(thread, "reviewer".into(), "try again")
            .unwrap();
        h.pump("wrong profile session is stopped", |server| {
            !server.panes[&pane].agent.as_ref().unwrap().running()
        });
        assert_eq!(session(&h, pane), original);
        assert!(
            h.events(pane)
                .iter()
                .any(|e| e["text"] == "Claude reported a different or missing profile session ID.")
        );
        assert!(
            !h.events(pane)
                .iter()
                .any(|e| e["text"] == "echo: try again")
        );
    }

    #[test]
    fn a_legacy_store_reader_cannot_start_a_profile_as_plain_claude() {
        let mut h = harness("profile-rollback");
        let thread = h.new_agent();
        let pane = mention(&mut h, thread, "first").unwrap();
        let agent = h.server.panes[&pane].agent.as_deref().unwrap();
        let store = h.server.store.as_ref().unwrap();
        let mut spec = agent.spec.clone();
        spec.provider = store
            .db
            .query_row(
                "SELECT provider FROM agents WHERE id = ?1",
                [&agent.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(spec.validate().unwrap_err().contains("not supported"));
    }

    #[test]
    fn an_old_closed_profile_session_keeps_its_session_id_only() {
        let mut h = harness("profile-prune");
        let thread = h.new_agent();
        let pane = mention(&mut h, thread, "first").unwrap();
        let session_id = session(&h, pane);
        h.server.command(0, Command::Close { pane }).unwrap();
        let path = Store::path(&h.dir, "test");
        h.server
            .store
            .as_mut()
            .unwrap()
            .db
            .execute(
                "UPDATE agents SET closed_ms = 1 WHERE closed_ms IS NOT NULL",
                [],
            )
            .unwrap();
        let thread_id = h.server.panes[&thread].agent.as_deref().unwrap().id.clone();
        let binding = Binding {
            thread: thread_id,
            handle: "reviewer".into(),
        }
        .to_json()
        .unwrap();
        let mut store = Store::open(&path).unwrap();
        let closed = store.closed_profile_agent(&binding).unwrap();
        assert_eq!(closed.session_id.as_deref(), Some(session_id.as_str()));
        assert_eq!(store.event_count(&closed.id), 0);
        // Once its thread is gone for good, so is the session.
        h.server
            .command(0, Command::Close { pane: thread })
            .unwrap();
        store
            .db
            .execute(
                "UPDATE agents SET closed_ms = 1 WHERE closed_ms IS NOT NULL",
                [],
            )
            .unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert!(store.closed_profile_agent(&binding).is_none());
    }

    #[test]
    fn a_session_that_cannot_be_saved_does_not_run() {
        let mut h = harness("profile-unsaved");
        let thread = h.new_agent();
        let failed_pane = h.server.next_pane();
        h.server
            .store
            .as_mut()
            .unwrap()
            .db
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON agents WHEN new.profile IS NOT NULL
                 BEGIN SELECT RAISE(ABORT, 'full'); END;",
            )
            .unwrap();
        let error = h
            .server
            .profile_mention(thread, "reviewer".into(), "go")
            .unwrap_err();
        assert!(error.contains("could not be saved"), "{error}");
        assert_eq!(h.server.panes.len(), 1);
        assert_ne!(h.server.next_pane(), failed_pane);
    }

    #[test]
    fn a_profile_requires_history_storage() {
        let mut h = harness("profile-without-store");
        let thread = h.new_agent();
        h.server.store = None;
        let error = h
            .server
            .profile_mention(thread, "reviewer".into(), "go")
            .unwrap_err();
        assert!(error.contains("history storage"), "{error}");
        assert_eq!(h.server.panes.len(), 1);
    }

    #[test]
    fn a_preset_cannot_widen_a_profiles_tools() {
        let h = harness("profile-widen");
        let profile = Profile::load(&h.server.profile_dir, "reviewer").unwrap();
        for arg in ["--tools", "--tools=Bash", "--plugin-dir", "--agents"] {
            let argv = vec!["claude".to_string(), arg.to_string()];
            let error = profile.validate_program(&argv).unwrap_err();
            assert!(error.contains("widen"), "{error}");
        }
        for arg in [
            "--continue",
            "-c",
            "-pc",
            "--resume=other",
            "-rother",
            "--session-id",
            "--fork-session",
            "--",
        ] {
            let argv = vec!["claude".to_string(), arg.to_string()];
            assert!(
                profile
                    .validate_program(&argv)
                    .unwrap_err()
                    .contains("perch selects"),
                "{arg}"
            );
        }
    }

    #[test]
    fn profile_files_are_checked() {
        let dir: PathBuf = Harness::new("profile-files").dir.join("p");
        std::fs::create_dir_all(&dir).unwrap();
        let load = |text: &str| {
            write_private(&dir.join("a.toml"), text);
            Profile::load(&dir, "a")
        };
        let base = "name = \"A\"\ninstructions = \"i\"\n";
        assert!(load(base).is_ok());
        assert!(load("name = \"A\"").is_err());
        assert!(load(&format!("{base}extra = 1")).is_err());
        assert!(load(&format!("{base}tools = [\"Bash(rm *)\"]")).is_err());
        assert!(load(&format!("{base}tools = [\"--x\"]")).is_err());
        assert!(load("name = \"A\\u202e\"\ninstructions = \"i\"").is_err());
        assert!(
            load(&format!(
                "{base}memory = \"{}\"",
                "x".repeat(MAX_PROFILE_BYTES)
            ))
            .is_err()
        );
        std::fs::set_permissions(dir.join("a.toml"), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        assert!(Profile::load(&dir, "a").unwrap_err().contains("mode 0600"));
        std::fs::write(dir.join("real"), base).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link.toml")).unwrap();
        assert!(Profile::load(&dir, "link").is_err());
        for handle in ["", "A", "../a", "a/b", "-a"] {
            assert!(Profile::load(&dir, handle).is_err(), "{handle}");
        }
    }
}

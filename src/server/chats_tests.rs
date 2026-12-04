//! "No folder" chats (#111): each gets a fresh, untrusted folder under
//! `[chats] dir`, clients learn where that is, and a chat folder moves out
//! to become a workspace only when nothing runs in it.

use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::agent_panes::tests::Harness;
use super::chats::{self, check_move, create, slug};
use crate::config::{ChatsConfig, Config};
use crate::proto::{Area, Command, NewChat, Request};

fn chat_agent(title: Option<&str>, prompt: Option<&str>) -> Command {
    Command::NewAgent {
        provider: None,
        preset: Some("fake-agent".into()),
        cwd: None,
        cwd_from: None,
        model: None,
        effort: None,
        prompt: prompt.map(String::from),
        area: Area {
            width: 80,
            height: 24,
        },
        permission_mode: None,
        confirm_bypass: false,
        continue_from: None,
        chat: Some(NewChat {
            title: title.map(String::from),
        }),
    }
}

fn harness(name: &str) -> (Harness, PathBuf) {
    let mut h = Harness::new(name);
    let root = h.dir.join("chats");
    h.server.cfg.chats.dir = Some(root.clone());
    (h, root)
}

fn agent_cwd(h: &Harness, pane: u32) -> PathBuf {
    h.server.panes[&pane]
        .agent
        .as_ref()
        .unwrap()
        .spec
        .cwd
        .clone()
        .unwrap()
}

fn move_chat(h: &mut Harness, path: &Path, dest: &Path) -> Value {
    h.server.request(Request::ChatToWorkspace {
        path: path.display().to_string(),
        dest: dest.display().to_string(),
        check: false,
    })
}

#[test]
fn chat_slugs_are_short_lowercase_ascii() {
    assert_eq!(slug("Fix the build!"), "fix-the-build");
    assert_eq!(slug("  --Ünïcode   ÄÖ 42 -- "), "n-code-42");
    assert_eq!(slug("../../etc/passwd"), "etc-passwd");
    assert_eq!(slug(""), "chat");
    assert_eq!(slug("日本語 ?!"), "chat");
    let long = slug(&"word ".repeat(40));
    assert!(long.len() <= 40, "{long}");
    assert!(!long.ends_with('-'), "{long}");
    assert_eq!(
        chats::title_of(Some("\n\n  First line \nsecond")),
        "First line"
    );
    assert_eq!(chats::title_of(None), "");
}

#[test]
fn chat_folders_never_reuse_an_existing_one() {
    let h = Harness::new("chats-collide");
    let root = h.dir.join("deep").join("chats");
    let first = create(&root, "2026-12-05", "Plan a trip").unwrap();
    assert_eq!(first.file_name().unwrap(), "2026-12-05-plan-a-trip");
    let mode = std::fs::metadata(&root).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    std::fs::write(first.join("notes.md"), "x").unwrap();
    let second = create(&root, "2026-12-05", "Plan a trip").unwrap();
    let third = create(&root, "2026-12-05", "plan  a TRIP").unwrap();
    assert_eq!(second.file_name().unwrap(), "2026-12-05-plan-a-trip-2");
    assert_eq!(third.file_name().unwrap(), "2026-12-05-plan-a-trip-3");
    assert_eq!(std::fs::read_dir(&second).unwrap().count(), 0);
    // A dangling symlink takes the name too: it is skipped, not followed.
    symlink(h.dir.join("elsewhere"), root.join("2026-12-05-x")).unwrap();
    let skipped = create(&root, "2026-12-05", "x").unwrap();
    assert_eq!(skipped.file_name().unwrap(), "2026-12-05-x-2");
    assert!(!h.dir.join("elsewhere").exists());
}

#[test]
fn a_symlinked_chats_folder_is_refused() {
    let h = Harness::new("chats-symlink-root");
    let real = h.dir.join("real");
    std::fs::create_dir(&real).unwrap();
    let link = h.dir.join("chats");
    symlink(&real, &link).unwrap();
    let e = create(&link, "2026-12-05", "x").unwrap_err();
    assert!(e.contains("symlink"), "{e}");
    assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
}

#[test]
fn the_chats_folder_comes_from_config() {
    let home = dirs::home_dir().unwrap();
    let default = ChatsConfig::default().resolved().unwrap();
    assert_eq!(default, home.join("perch").join("chats"));
    let (cfg, _) = parse("[chats]\ndir = \"~/notes/chats\"\n");
    assert_eq!(cfg.chats.resolved().unwrap(), home.join("notes/chats"));
    let (cfg, _) = parse("[chats]\ndir = \"/srv/chats\"\n");
    assert_eq!(cfg.chats.resolved().unwrap(), PathBuf::from("/srv/chats"));
    let (cfg, _) = parse("[chats]\ndir = \"chats\"\n");
    assert!(cfg.chats.resolved().is_err());
    let (cfg, _) = parse("");
    assert!(cfg.chats.dir.is_none());
}

fn parse(text: &str) -> (Config, ()) {
    (toml::from_str(text).unwrap(), ())
}

#[test]
fn clients_are_told_where_chats_live() {
    let (mut h, root) = harness("chats-welcome");
    h.attach(1);
    let welcome = h
        .messages(0)
        .into_iter()
        .find(|m| m["t"] == "welcome")
        .unwrap();
    assert_eq!(welcome["chats_dir"], root.display().to_string());
    let features = welcome["features"].as_array().unwrap();
    assert!(features.iter().any(|f| f == "chats"), "{features:?}");
}

#[test]
fn a_no_folder_chat_starts_in_a_fresh_untrusted_folder() {
    let (mut h, root) = harness("chats-spawn");
    h.server
        .command(0, chat_agent(Some("Fix the build!"), Some("hi")))
        .unwrap();
    let pane = *h.server.panes.keys().max().unwrap();
    let dir = agent_cwd(&h, pane);
    let root = root.canonicalize().unwrap();
    assert_eq!(dir.parent(), Some(root.as_path()));
    let name = dir.file_name().unwrap().to_str().unwrap().to_string();
    assert_eq!(name, format!("{}-fix-the-build", chats::today()));
    assert!(dir.is_dir());
    assert!(
        !h.server.trust.contains(&dir),
        "chat folders are never trusted"
    );
    assert!(
        !h.server.panes[&pane]
            .agent
            .as_ref()
            .unwrap()
            .spec
            .project_settings
    );

    // No title: the prompt's first line names it; the same name gets -2.
    h.server
        .command(0, chat_agent(None, Some("Fix the build!\nmore")))
        .unwrap();
    let second = *h.server.panes.keys().max().unwrap();
    assert_eq!(
        agent_cwd(&h, second).file_name().unwrap().to_str().unwrap(),
        format!("{name}-2")
    );

    // A chat never takes a folder from the client.
    let mut with_cwd = chat_agent(Some("x"), None);
    if let Command::NewAgent { cwd, .. } = &mut with_cwd {
        *cwd = Some(h.dir.clone());
    }
    let e = h.server.command(0, with_cwd).unwrap_err();
    assert!(e.contains("own folder"), "{e}");

    // A refused start leaves no empty folder behind.
    let mut bad = chat_agent(Some("refused"), None);
    if let Command::NewAgent { preset, .. } = &mut bad {
        *preset = Some("no-such-preset".into());
    }
    assert!(h.server.command(0, bad).is_err());
    assert!(!root.join(format!("{}-refused", chats::today())).exists());
}

#[test]
fn without_the_chat_flag_an_agent_still_needs_a_folder() {
    let (mut h, root) = harness("chats-no-flag");
    let mut cmd = chat_agent(None, None);
    if let Command::NewAgent { chat, .. } = &mut cmd {
        *chat = None;
    }
    let e = h.server.command(0, cmd).unwrap_err();
    assert!(e.contains("needs a folder"), "{e}");
    assert!(!root.exists(), "no chat folder without the flag");
}

#[test]
fn a_chat_moves_out_only_when_nothing_runs_in_it() {
    let (mut h, _) = harness("chats-move");
    h.server
        .command(0, chat_agent(Some("Draft"), None))
        .unwrap();
    let pane = *h.server.panes.keys().max().unwrap();
    let dir = agent_cwd(&h, pane);
    std::fs::write(dir.join("draft.md"), "x").unwrap();
    let dest = h.dir.join("project");

    // A dry run answers while the agent still runs and moves nothing.
    let check = h.server.request(Request::ChatToWorkspace {
        path: dir.display().to_string(),
        dest: dest.display().to_string(),
        check: true,
    });
    assert_eq!(check["ok"], true, "{check}");
    assert!(dir.is_dir() && !dest.exists());
    // A stale trust entry for the destination does not carry over.
    std::fs::create_dir(&dest).unwrap();
    h.server.trust.trust(&dest).unwrap();
    std::fs::remove_dir(&dest).unwrap();

    let busy = move_chat(&mut h, &dir, &dest);
    assert_eq!(busy["ok"], false);
    assert!(
        busy["error"].as_str().unwrap().contains("still runs"),
        "{busy}"
    );
    assert!(!dest.exists());

    h.server.command(0, Command::Close { pane }).unwrap();
    let moved = move_chat(&mut h, &dir, &dest);
    assert_eq!(moved["ok"], true, "{moved}");
    let canon = h.dir.canonicalize().unwrap().join("project");
    assert_eq!(moved["path"], canon.display().to_string());
    assert!(canon.join("draft.md").is_file());
    assert!(!dir.exists());
    assert!(!h.server.trust.contains(&canon));
}

#[test]
fn chat_moves_are_checked() {
    let h = Harness::new("chats-move-checks");
    let root = h.dir.join("chats");
    let chat = create(&root, "2026-12-05", "a").unwrap();
    let free = h.dir.join("free");

    // Outside the chats folder, or deeper inside one.
    let outside = h.dir.join("outside");
    std::fs::create_dir(&outside).unwrap();
    let e = check_move(&root, &outside, &free).unwrap_err();
    assert!(e.contains("not a chat folder"), "{e}");
    let nested = chat.join("sub");
    std::fs::create_dir(&nested).unwrap();
    let e = check_move(&root, &nested, &free).unwrap_err();
    assert!(e.contains("not a chat folder"), "{e}");
    let e = check_move(&root, &chat.join("../../outside"), &free).unwrap_err();
    assert!(e.contains("not a chat folder"), "{e}");

    // A symlink in the chats folder, even to a real chat.
    let link = root.join("2026-12-05-link");
    symlink(&outside, &link).unwrap();
    let e = check_move(&root, &link, &free).unwrap_err();
    assert!(e.contains("symlink"), "{e}");

    // The destination must be new, absolute, in an existing folder, and not
    // inside the chat.
    let e = check_move(&root, &chat, &outside).unwrap_err();
    assert!(e.contains("already exists"), "{e}");
    let e = check_move(&root, &chat, Path::new("relative")).unwrap_err();
    assert!(e.contains("absolute"), "{e}");
    let e = check_move(&root, &chat, &h.dir.join("missing/x")).unwrap_err();
    assert!(e.contains("not a folder"), "{e}");
    let e = check_move(&root, &chat, &chat.join("inner")).unwrap_err();
    assert!(e.contains("into itself"), "{e}");
    let dangling = h.dir.join("dangling");
    symlink(h.dir.join("nowhere"), &dangling).unwrap();
    let e = check_move(&root, &chat, &dangling).unwrap_err();
    assert!(e.contains("already exists"), "{e}");

    let (source, dest) = check_move(&root, &chat, &free).unwrap();
    assert_eq!(source, chat.canonicalize().unwrap());
    assert_eq!(dest, h.dir.canonicalize().unwrap().join("free"));
}

#[test]
fn moving_a_chat_needs_a_client_outside_every_pane() {
    let req = Request::ChatToWorkspace {
        path: "/a".into(),
        dest: "/b".into(),
        check: false,
    };
    assert!(req.refused_in_pane());
    let msg = crate::proto::ClientMsg::Request { id: 1, req };
    let access = super::remote::access(&msg);
    assert!(crate::auth::Scope::View.check(access).is_err());
    assert!(crate::auth::Scope::Full.check(access).is_ok());
}

#[test]
fn only_folders_named_like_chats_move_out() {
    let h = Harness::new("chats-move-names");
    let root = h.dir.join("chats");
    let chat = create(&root, "2026-12-05", "a").unwrap();
    let other = root.join("notes");
    std::fs::create_dir(&other).unwrap();
    let free = h.dir.join("free");
    let e = check_move(&root, &other, &free).unwrap_err();
    assert!(e.contains("not named"), "{e}");
    assert!(check_move(&root, &chat, &free).is_ok());
}

#[test]
fn the_chats_folder_is_never_home_or_root() {
    let mut cfg = crate::config::Config::default();
    cfg.chats.dir = Some("~".into());
    assert!(cfg.chats.resolved().is_err());
    cfg.chats.dir = Some("/".into());
    assert!(cfg.chats.resolved().is_err());
}

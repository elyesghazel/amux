use super::*;
use crate::proto::Request;
use crate::server::agent_panes::tests::Harness;
use crate::server::worktree::tests::{repo, sh_git};
use std::os::unix::ffi::OsStrExt;

fn target(dir: &Path, trusted: bool) -> Target {
    Target {
        dir: dir.to_path_buf(),
        repo: None,
        trusted,
    }
}

fn file<'a>(v: &'a Value, path: &str) -> &'a Value {
    v["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == path)
        .unwrap_or_else(|| panic!("{path} not in {v}"))
}

fn hunks(v: &Value, path: &str, side: &str) -> Vec<String> {
    file(v, path)[side]["hunks"]
        .as_array()
        .map(|a| a.iter().map(|h| h.as_str().unwrap().to_string()).collect())
        .unwrap_or_default()
}

/// A file of 30 numbered lines, committed, then changed at its top and its
/// bottom: two hunks.
fn two_hunks(name: &str) -> (PathBuf, PathBuf) {
    let (dir, repo) = repo(name);
    let lines: Vec<String> = (1..=30).map(|n| format!("line {n}")).collect();
    std::fs::write(repo.join("f.txt"), lines.join("\n") + "\n").unwrap();
    sh_git(&repo, &["add", "f.txt"]);
    sh_git(&repo, &["commit", "-q", "-m", "f"]);
    let mut changed = lines.clone();
    changed[1] = "line 2 changed".into();
    changed[27] = "line 28 changed".into();
    std::fs::write(repo.join("f.txt"), changed.join("\n") + "\n").unwrap();
    (dir, repo)
}

#[test]
fn hunks_stage_unstage_and_revert_one_at_a_time() {
    let (dir, repo) = two_hunks("diff-hunks");
    std::fs::write(repo.join("new.txt"), "fresh\n").unwrap();
    let v = snapshot(target(&repo, true)).unwrap();
    assert_eq!(file(&v, "f.txt")["status"], "modified");
    let unstaged = hunks(&v, "f.txt", "unstaged");
    assert_eq!(unstaged.len(), 2, "{v}");
    assert!(unstaged[0].starts_with("@@ ") && unstaged[0].contains("+line 2 changed"));
    assert!(file(&v, "f.txt")["staged"].is_null());
    let new = file(&v, "new.txt");
    assert_eq!(new["status"], "untracked");
    assert!(
        new["untracked"]["hunks"][0]
            .as_str()
            .unwrap()
            .contains("+fresh")
    );

    // Stage the first hunk: it moves to the index, the second stays.
    apply(
        target(&repo, true),
        "f.txt".into(),
        HunkAction::Stage,
        unstaged[0].clone(),
    )
    .unwrap();
    let cached = sh_git(&repo, &["diff", "--cached"]);
    assert!(
        cached.contains("+line 2 changed") && !cached.contains("line 28 changed"),
        "{cached}"
    );
    let v = snapshot(target(&repo, true)).unwrap();
    let staged = hunks(&v, "f.txt", "staged");
    assert_eq!(staged.len(), 1);
    assert_eq!(hunks(&v, "f.txt", "unstaged").len(), 1);

    // A hunk the file no longer has (a stale view) is refused.
    let stale = apply(
        target(&repo, true),
        "f.txt".into(),
        HunkAction::Stage,
        unstaged[0].clone(),
    );
    assert!(stale.unwrap_err().contains("changed since"));

    // Unstage it again.
    apply(
        target(&repo, true),
        "f.txt".into(),
        HunkAction::Unstage,
        staged[0].clone(),
    )
    .unwrap();
    assert_eq!(sh_git(&repo, &["diff", "--cached"]), "");

    // Revert the second hunk in the file; the first stays.
    apply(
        target(&repo, true),
        "f.txt".into(),
        HunkAction::Revert,
        unstaged[1].clone(),
    )
    .unwrap();
    let text = std::fs::read_to_string(repo.join("f.txt")).unwrap();
    assert!(
        text.contains("line 2 changed") && text.contains("line 28\n"),
        "{text}"
    );

    // Untracked: staged whole, never hunk by hunk.
    let hunk = apply(
        target(&repo, true),
        "new.txt".into(),
        HunkAction::Stage,
        "x".into(),
    );
    assert!(hunk.is_err());
    apply(
        target(&repo, true),
        "new.txt".into(),
        HunkAction::StageFile,
        String::new(),
    )
    .unwrap();
    assert!(sh_git(&repo, &["diff", "--cached", "--name-only"]).contains("new.txt"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn paths_must_be_files_git_lists_as_changed() {
    let (dir, repo) = two_hunks("diff-paths");
    std::fs::write(dir.join("outside.txt"), "x\n").unwrap();
    for path in ["README", "../outside.txt", "/etc/passwd", "", "*"] {
        let r = apply(
            target(&repo, true),
            path.into(),
            HunkAction::StageFile,
            String::new(),
        );
        assert!(r.is_err(), "{path}");
    }
    assert_eq!(sh_git(&repo, &["diff", "--cached"]), "");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_untrusted_repository_with_a_filter_is_refused_and_runs_nothing() {
    let (dir, repo) = two_hunks("diff-filter");
    let marker = dir.join("ran");
    sh_git(
        &repo,
        &[
            "config",
            "filter.x.clean",
            &format!("touch {}; cat", marker.display()),
        ],
    );
    std::fs::write(repo.join(".gitattributes"), "*.txt filter=x\n").unwrap();
    let e = snapshot(target(&repo, false)).unwrap_err();
    assert!(e.contains("filter"), "{e}");
    let e = apply(
        target(&repo, false),
        "f.txt".into(),
        HunkAction::Stage,
        "x".into(),
    )
    .unwrap_err();
    assert!(e.contains("filter"), "{e}");
    assert!(!marker.exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_linked_worktree_is_read_through_the_main_repository() {
    let (dir, repo) = repo("diff-linked");
    let wt = dir.join("wt");
    sh_git(
        &repo,
        &["worktree", "add", "-q", "-b", "side", wt.to_str().unwrap()],
    );
    let wt = std::fs::canonicalize(wt).unwrap();
    std::fs::write(wt.join("README"), "hi\nmore\n").unwrap();
    let t = Target {
        dir: wt.clone(),
        repo: Some(repo.clone()),
        trusted: false,
    };
    let v = snapshot(t.clone()).unwrap();
    assert!(hunks(&v, "README", "unstaged")[0].contains("+more"), "{v}");
    // A swapped `.git` file is not followed.
    std::fs::write(wt.join(".git"), "gitdir: /nowhere\n").unwrap();
    let v = snapshot(t).unwrap();
    assert!(hunks(&v, "README", "unstaged")[0].contains("+more"), "{v}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_comment_prompt_quotes_the_line() {
    let p = comment_prompt("src/a.rs", Some(12), "let x = 1;", "  use a const  ");
    assert_eq!(
        p,
        "Review comment on `src/a.rs` line 12:\n```\nlet x = 1;\n```\nuse a const"
    );
    let p = comment_prompt("a.md", None, "```` ~~~~", "why");
    assert!(p.contains("`````\n```` ~~~~\n`````\n"), "{p}");
}

#[test]
fn a_diff_comment_arrives_in_the_workspace_agent_as_a_prompt() {
    let mut h = Harness::new("diff-comment");
    let pane = h.new_agent();
    let ws = h.server.workspaces[h.server.ws_of(pane).unwrap()].id;
    let v = h.server.request(Request::DiffComment {
        ws,
        path: "src/a.rs".into(),
        line: Some(3),
        quote: "fn a() {}".into(),
        text: "rename this".into(),
        pane: None,
    });
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["pane"], pane);
    h.pump("reply", |s| {
        s.panes[&pane].state == crate::proto::AgentState::Done
    });
    let user = h
        .events(pane)
        .into_iter()
        .find(|e| e["kind"] == "user")
        .unwrap();
    assert!(
        user["text"]
            .as_str()
            .unwrap()
            .starts_with("Review comment on `src/a.rs` line 3:"),
        "{user}"
    );
    // Wrong workspace, foreign pane, empty text and odd paths are refused.
    for (ws, pane, text, path) in [
        (ws + 99, None, "x", "a"),
        (ws, Some(pane + 99), "x", "a"),
        (ws, None, " ", "a"),
        (ws, None, "x", "a`b"),
        (ws, None, "x", "a\nb"),
    ] {
        let v = h.server.request(Request::DiffComment {
            ws,
            path: path.into(),
            line: None,
            quote: String::new(),
            text: text.into(),
            pane,
        });
        assert_eq!(v["ok"], false, "{v}");
    }
}

#[test]
fn diff_requests_are_refused_inside_panes() {
    for req in [
        Request::WorkspaceDiff { ws: 1 },
        Request::DiffHunk {
            ws: 1,
            path: "a".into(),
            action: HunkAction::Stage,
            hunk: String::new(),
        },
        Request::DiffComment {
            ws: 1,
            path: "a".into(),
            line: None,
            quote: String::new(),
            text: "x".into(),
            pane: None,
        },
    ] {
        assert!(req.refused_in_pane(), "{req:?}");
        assert!(super::super::in_pane_error(&req).contains("diff panel"));
    }
}

#[test]
fn a_git_file_or_core_worktree_cannot_point_the_panel_elsewhere() {
    let (dir, other) = repo("diff-gitfile");
    // A folder whose `.git` is a file naming another repository.
    let planted = dir.join("planted");
    std::fs::create_dir_all(&planted).unwrap();
    std::fs::write(
        planted.join(".git"),
        format!("gitdir: {}\n", other.join(".git").display()),
    )
    .unwrap();
    std::fs::write(planted.join("README"), "planted\n").unwrap();
    let e = snapshot(target(&planted, false)).unwrap_err();
    assert!(e.contains(".git"), "{e}");
    // `core.worktree` pointing out of the repository is ignored.
    let (dir2, repo2) = two_hunks("diff-coreworktree");
    std::fs::write(dir2.join("secret.txt"), "s\n").unwrap();
    sh_git(&repo2, &["config", "core.worktree", dir2.to_str().unwrap()]);
    let v = snapshot(target(&repo2, false)).unwrap();
    let paths: Vec<_> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].clone())
        .collect();
    assert_eq!(paths, ["f.txt"], "{v}");
    let e = apply(
        target(&repo2, false),
        "secret.txt".into(),
        HunkAction::StageFile,
        String::new(),
    );
    assert!(e.is_err());
    assert_eq!(sh_git(&other, &["diff", "--cached"]), "");
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(dir2);
}

#[test]
fn large_files_and_fifos_are_listed_without_hunks() {
    let (dir, repo) = two_hunks("diff-large");
    std::fs::write(repo.join("big.txt"), "x\n".repeat(200_000)).unwrap();
    let fifo = repo.join("pipe");
    let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: creates a FIFO at a path we own.
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let v = snapshot(target(&repo, true)).unwrap();
    assert_eq!(file(&v, "big.txt")["untracked"]["too_large"], true, "{v}");
    assert_eq!(hunks(&v, "f.txt", "unstaged").len(), 2);
    let _ = std::fs::remove_dir_all(dir);
}

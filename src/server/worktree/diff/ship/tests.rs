use super::*;
use crate::proto::Request;
use crate::server::worktree::tests::{repo, sh_git};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn target(dir: &Path, trusted: bool) -> Target {
    Target {
        dir: dir.to_path_buf(),
        repo: None,
        trusted,
    }
}

/// A repository with an identity and a bare `origin` it has pushed main to.
fn with_origin(name: &str) -> (PathBuf, PathBuf, PathBuf) {
    let (dir, repo) = repo(name);
    sh_git(&repo, &["config", "user.name", "perch"]);
    sh_git(&repo, &["config", "user.email", "perch@example.invalid"]);
    let origin = dir.join("origin.git");
    sh_git(&dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    sh_git(
        &repo,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    sh_git(&repo, &["push", "-q", "-u", "origin", "main"]);
    sh_git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    (dir, repo, origin)
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[test]
fn a_test_repo_gets_a_commit_a_push_and_a_pr() {
    let (dir, repo, origin) = with_origin("ship-flow");
    sh_git(&repo, &["checkout", "-q", "-b", "fix/login-button"]);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    std::fs::write(repo.join("README"), "changed\n").unwrap();

    let state = git_state(target(&repo, true)).unwrap();
    assert_eq!(state["branch"], "fix/login-button", "{state}");
    assert_eq!(state["remote"], "origin");
    assert_eq!(state["base"], "main");
    assert_eq!(state["staged"].as_array().unwrap().len(), 0);
    assert_eq!(state["changed"], 2);
    assert_eq!(state["draft_message"], "Update 2 files");

    let v = commit(target(&repo, true), "Fix the login button\n".into(), true).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["subject"], "Fix the login button");
    assert_eq!(sh_git(&repo, &["status", "--porcelain"]), "");

    let v = push(target(&repo, true), None, None).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    let head = sh_git(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(
        sh_git(&origin, &["rev-parse", "refs/heads/fix/login-button"]),
        head
    );
    // The first push set the upstream.
    assert_eq!(
        sh_git(&repo, &["config", "--get", "branch.fix/login-button.merge"]),
        "refs/heads/fix/login-button"
    );

    let state = git_state(target(&repo, true)).unwrap();
    assert_eq!(state["upstream_sha"], head.as_str(), "{state}");
    assert_eq!(state["ahead"], 0);
    assert_eq!(state["pr_title"], "Fix the login button");
    assert_eq!(state["pr_body"], "- Fix the login button");

    let log = dir.join("gh.log");
    let gh = script(
        &dir,
        "gh",
        &format!(
            "printf '%s\\n' \"$@\" > {log}\ncat >> {log}\necho https://github.com/o/r/pull/7\n",
            log = log.display()
        ),
    );
    let v = pr_create(
        target(&repo, true),
        gh.as_os_str(),
        "Fix the login button".into(),
        "Body with `code`\n".into(),
        None,
        true,
    )
    .unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(v["url"], "https://github.com/o/r/pull/7");
    let args = std::fs::read_to_string(&log).unwrap();
    assert!(
        args.starts_with(
            "pr\ncreate\n--head\nfix/login-button\n--base\nmain\n--title\nFix the login button\n--body-file\n-\n--draft\nBody with `code`"
        ),
        "{args}"
    );
}

#[test]
fn a_failing_hook_shows_its_output() {
    let (_dir, repo, _) = with_origin("ship-hook");
    let hooks = repo.join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    script(
        &hooks,
        "pre-commit",
        "echo 'lint: src/a.rs:3 unused variable' >&2\nexit 1\n",
    );
    std::fs::write(repo.join("README"), "changed\n").unwrap();
    let before = sh_git(&repo, &["rev-parse", "HEAD"]);
    let v = commit(target(&repo, true), "Change".into(), true).unwrap();
    assert_eq!(v["ok"], false, "{v}");
    assert!(
        v["output"]
            .as_str()
            .unwrap()
            .contains("lint: src/a.rs:3 unused variable"),
        "{v}"
    );
    assert_eq!(sh_git(&repo, &["rev-parse", "HEAD"]), before);
}

#[test]
fn untrusted_folders_neither_commit_nor_push_nor_call_gh() {
    let (dir, repo, _) = with_origin("ship-untrusted");
    let hooks = repo.join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let ran = dir.join("ran");
    script(&hooks, "pre-commit", &format!("touch {}\n", ran.display()));
    std::fs::write(repo.join("README"), "changed\n").unwrap();
    let gh = script(&dir, "gh", &format!("touch {}\n", ran.display()));
    let e = commit(target(&repo, false), "x".into(), true).unwrap_err();
    assert!(e.contains("trust the folder"), "{e}");
    let e = push(target(&repo, false), None, None).unwrap_err();
    assert!(e.contains("trust the folder"), "{e}");
    assert!(pr_status(target(&repo, false), gh.as_os_str()).is_err());
    assert!(
        pr_create(
            target(&repo, false),
            gh.as_os_str(),
            "t".into(),
            String::new(),
            None,
            false
        )
        .is_err()
    );
    assert!(!ran.exists());
    // Reading the state is fine and says it is untrusted.
    let v = git_state(target(&repo, false)).unwrap();
    assert_eq!(v["trusted"], false);
}

#[test]
fn no_force_push_without_a_lease() {
    let (dir, repo, origin) = with_origin("ship-lease");
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    commit(target(&repo, true), "A".into(), true).unwrap();
    assert_eq!(push(target(&repo, true), None, None).unwrap()["ok"], true);
    let pushed = sh_git(&repo, &["rev-parse", "HEAD"]);
    // History rewritten locally: the remote has a commit this one lacks.
    sh_git(&repo, &["commit", "-q", "--amend", "-m", "A again"]);
    let v = push(target(&repo, true), None, None).unwrap();
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(v["rejected"], true, "{v}");
    assert_eq!(sh_git(&origin, &["rev-parse", "main"]), pushed);

    // Someone else pushes meanwhile: a lease on what we saw is stale.
    let other = dir.join("other");
    sh_git(
        &dir,
        &[
            "clone",
            "-q",
            origin.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    std::fs::write(other.join("b.txt"), "b\n").unwrap();
    sh_git(&other, &["add", "b.txt"]);
    sh_git(&other, &["commit", "-q", "-m", "B"]);
    sh_git(&other, &["push", "-q", "origin", "main"]);
    let theirs = sh_git(&other, &["rev-parse", "HEAD"]);
    let v = push(target(&repo, true), Some(pushed.clone()), Some(1)).unwrap();
    assert_eq!(v["ok"], false, "{v}");
    assert_eq!(sh_git(&origin, &["rev-parse", "main"]), theirs);

    // After a fetch the state lists the commits a lease push drops, and a
    // lease confirmed for fewer of them than there are is refused.
    sh_git(&repo, &["fetch", "-q", "origin"]);
    let state = git_state(target(&repo, true)).unwrap();
    assert_eq!(state["upstream_sha"], theirs.as_str(), "{state}");
    assert_eq!(state["behind"], 2, "{state}");
    let shown = state["behind_commits"].as_array().unwrap();
    assert_eq!(shown.len(), 2, "{state}");
    assert!(shown[0].as_str().unwrap().ends_with("perch: B"), "{state}");
    let e = push(target(&repo, true), Some(theirs.clone()), Some(1)).unwrap_err();
    assert!(e.contains("not shown"), "{e}");
    assert!(push(target(&repo, true), Some(theirs.clone()), None).is_err());
    assert_eq!(sh_git(&origin, &["rev-parse", "main"]), theirs);

    // With a lease on what the remote has now, it is replaced.
    let v = push(target(&repo, true), Some(theirs), Some(2)).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert_eq!(
        sh_git(&origin, &["rev-parse", "main"]),
        sh_git(&repo, &["rev-parse", "HEAD"])
    );

    // A lease must be a full hash, never a bare `--force`.
    assert!(push(target(&repo, true), Some("main".into()), Some(0)).is_err());
    assert!(push(target(&repo, true), Some(String::new()), Some(0)).is_err());
}

#[test]
fn pr_checks_are_summarised() {
    let (dir, repo, _) = with_origin("ship-checks");
    let json = r#"[{"number":7,"url":"https://github.com/o/r/pull/7","state":"OPEN","isDraft":false,"statusCheckRollup":[{"conclusion":"SUCCESS","status":"COMPLETED"},{"conclusion":"","status":"IN_PROGRESS"},{"state":"SUCCESS"}]}]"#;
    let gh = script(&dir, "gh", &format!("cat <<'EOF'\n{json}\nEOF\n"));
    let v = pr_status(target(&repo, true), gh.as_os_str()).unwrap();
    assert_eq!(v["pr"]["checks"], "pending", "{v}");
    assert_eq!(v["pr"]["passed"], 2);
    assert_eq!(v["pr"]["number"], 7);

    let failing = json.replace("\"conclusion\":\"\"", "\"conclusion\":\"FAILURE\"");
    let gh = script(&dir, "gh2", &format!("cat <<'EOF'\n{failing}\nEOF\n"));
    let v = pr_status(target(&repo, true), gh.as_os_str()).unwrap();
    assert_eq!(v["pr"]["checks"], "fail", "{v}");

    // By branch name: `gh pr list --head main`, never `gh pr view 123`.
    let log = dir.join("gh3.log");
    let none = script(
        &dir,
        "gh3",
        &format!("printf '%s ' \"$@\" > {}\necho '[]'\n", log.display()),
    );
    let v = pr_status(target(&repo, true), none.as_os_str()).unwrap();
    assert!(v["pr"].is_null(), "{v}");
    let args = std::fs::read_to_string(&log).unwrap();
    assert!(
        args.starts_with("pr list --head main --state all --limit 1 "),
        "{args}"
    );

    // A non-https link from gh is not passed on to the client.
    let bad = script(
        &dir,
        "gh4",
        "echo '[{\"number\":1,\"url\":\"javascript:alert(1)\"}]'\n",
    );
    assert!(pr_status(target(&repo, true), bad.as_os_str()).is_err());
}

#[test]
fn drafts_follow_the_staged_files_and_commits() {
    assert_eq!(draft_message(&[]), "");
    assert_eq!(draft_message(&["src/a.rs".into()]), "Update src/a.rs");
    assert_eq!(
        draft_message(&["src/a.rs".into(), "src/b.rs".into()]),
        "Update 2 files in src"
    );
    assert_eq!(
        draft_message(&["a.rs".into(), "src/b.rs".into()]),
        "Update 2 files"
    );
    let (title, body) = draft_pr("p5/git-actions", &["Two".into(), "One".into()]);
    assert_eq!(title, "Git actions");
    assert_eq!(body, "- One\n- Two");
}

#[test]
fn names_that_look_like_options_are_refused() {
    assert!(!plain_name("--upload-pack=x"));
    assert!(!plain_name("a..b"));
    assert!(!plain_name("a b"));
    assert!(plain_name("feature/x-1"));
    let (_dir, repo, _) = with_origin("ship-names");
    let e = pr_create(
        target(&repo, true),
        OsStr::new("/bin/false"),
        "t".into(),
        String::new(),
        Some("--web".into()),
        false,
    )
    .unwrap_err();
    assert!(e.contains("base"), "{e}");
    let e = pr_create(
        target(&repo, true),
        OsStr::new("/bin/false"),
        "two\nlines".into(),
        String::new(),
        None,
        false,
    )
    .unwrap_err();
    assert!(e.contains("title"), "{e}");
}

#[test]
fn ship_requests_are_refused_inside_panes_and_from_view_devices() {
    use crate::auth::Scope;
    use crate::proto::ClientMsg;
    use crate::server::remote::access;
    for req in [
        Request::WorkspaceGit { ws: 1 },
        Request::WorkspaceCommit {
            ws: 1,
            message: "m".into(),
            all: true,
        },
        Request::WorkspacePush {
            ws: 1,
            lease: None,
            dropping: None,
        },
        Request::WorkspacePr { ws: 1 },
        Request::WorkspacePrCreate {
            ws: 1,
            title: "t".into(),
            body: String::new(),
            base: None,
            draft: false,
        },
    ] {
        assert!(req.refused_in_pane(), "{req:?}");
        assert!(crate::server::worktree::in_pane_error(&req).contains("commit, push and PR"));
        assert!(crate::server::worktree::is_async(&req));
        let msg = ClientMsg::Request { id: 1, req };
        assert!(Scope::View.check(access(&msg)).is_err());
        assert!(Scope::Full.check(access(&msg)).is_ok());
    }
}

#[test]
fn push_goes_where_git_would_and_gh_sees_the_pinned_repository() {
    let (dir, repo, origin) = with_origin("ship-pushremote");
    sh_git(&dir, &["init", "-q", "--bare", "-b", "main", "fork.git"]);
    let fork = dir.join("fork.git");
    sh_git(&repo, &["remote", "add", "fork", fork.to_str().unwrap()]);
    sh_git(&repo, &["config", "remote.pushDefault", "fork"]);
    sh_git(&repo, &["checkout", "-q", "-b", "topic"]);
    std::fs::write(repo.join("new.txt"), "n\n").unwrap();
    let state = git_state(target(&repo, true)).unwrap();
    assert_eq!(state["untracked"][0], "new.txt", "{state}");
    assert_eq!(state["untracked_count"], 1);
    commit(target(&repo, true), "N".into(), true).unwrap();
    let v = push(target(&repo, true), None, None).unwrap();
    assert_eq!(v["remote"], "fork", "{v}");
    let head = sh_git(&repo, &["rev-parse", "HEAD"]);
    assert_eq!(sh_git(&fork, &["rev-parse", "topic"]), head);
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(&origin)
            .args(["rev-parse", "--verify", "--quiet", "topic"])
            .output()
            .unwrap()
            .stdout
            .is_empty()
    );

    let log = dir.join("env.log");
    let gh = script(
        &dir,
        "gh",
        &format!(
            "echo \"$GIT_DIR|$GIT_WORK_TREE|$GIT_CONFIG_PARAMETERS|$GH_PROMPT_DISABLED\" > {}\necho '[]'\n",
            log.display()
        ),
    );
    pr_status(target(&repo, true), gh.as_os_str()).unwrap();
    let env = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        env.trim(),
        format!(
            "{}|{}|'core.fsmonitor=false' 'protocol.ext.allow=never'|1",
            repo.join(".git").display(),
            repo.display()
        )
    );
}

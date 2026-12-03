//! A git worktree and branch per workspace (#40).
//!
//! git always runs as an argument vector, never through a shell, with `--`
//! before user-supplied paths and names refused when they start with `-`.
//! Hooks and `core.fsmonitor` are off for repositories not trusted in perch,
//! so creating or checking a worktree never runs code from the repository's
//! own config. A worktree is never removed while it has uncommitted changes
//! or commits no other branch or remote has, unless forced, and its branch is
//! never deleted.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use ratatui::layout::Rect;
use serde_json::{Value, json};

use super::state::Server;
use crate::layout::inner;
use crate::proto::{WorkspaceId, WorktreeMeta, WorktreeSpec};

/// Longest branch or base name accepted.
const MAX_NAME: usize = 200;

/// Run git in `dir` and return its trimmed stdout, or its stderr as the error.
fn git<I, S>(dir: &Path, trusted: bool, args: I) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new("git");
    // Variables that would point git at another repository or index.
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(dir)
        .args(["-c", "core.fsmonitor=false"]);
    if !trusted {
        cmd.args(["-c", "core.hooksPath=/dev/null"]);
    }
    let out = cmd
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        Err(match err.lines().last() {
            Some(line) => line.chars().take(300).collect(),
            None => format!("git failed ({})", out.status),
        })
    }
}

/// A name git takes as an argument: not empty, no leading `-`, no control
/// characters, not too long.
fn plain_name(what: &str, name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(format!("{what} is empty"));
    }
    if name.len() > MAX_NAME {
        return Err(format!("{what} is longer than {MAX_NAME} bytes"));
    }
    if name.starts_with('-') {
        return Err(format!("{what} must not start with '-'"));
    }
    if name.chars().any(char::is_control) {
        return Err(format!("{what} contains control characters"));
    }
    Ok(())
}

/// A new branch name: `git check-ref-format --branch` must accept it as is
/// (no `@{-1}` shorthands), and `HEAD` is not one.
pub fn validate_branch(name: &str) -> Result<(), String> {
    plain_name("branch name", name)?;
    if name.contains("@{") || name == "@" || name == "HEAD" {
        return Err(format!("'{name}' is not a valid branch name"));
    }
    match git(
        Path::new("/"),
        false,
        ["check-ref-format", "--branch", name],
    ) {
        Ok(out) if out == name => Ok(()),
        _ => Err(format!("'{name}' is not a valid branch name")),
    }
}

/// The main working tree of the repository `dir` is in (for a linked
/// worktree, its main repository's). Bare repositories are refused.
pub fn repo_root(dir: &Path) -> Result<PathBuf, String> {
    let not_repo = |_| format!("{} is not in a git repository", dir.display());
    let bare = git(dir, false, ["rev-parse", "--is-bare-repository"]).map_err(not_repo)?;
    if bare == "true" {
        return Err("bare repositories have no working tree to branch from".into());
    }
    let common = git(
        dir,
        false,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_err(not_repo)?;
    let common = PathBuf::from(common);
    match (common.file_name(), common.parent()) {
        (Some(name), Some(root)) if name == ".git" => {
            std::fs::canonicalize(root).map_err(|e| format!("{}: {e}", root.display()))
        }
        _ => Err("the repository's git dir is not a .git folder in its working tree".into()),
    }
}

/// The folder name for a branch: `feat/login` is `feat-login`.
fn slug(branch: &str) -> String {
    branch
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '-',
        })
        .collect()
}

/// Where the worktree for `branch` of `root` goes, and whether that place
/// may lie inside the repository's working tree (only when configured so).
fn default_path(root: &Path, branch: &str, configured: Option<&Path>) -> Result<PathBuf, String> {
    let name = root
        .file_name()
        .ok_or("the repository has no folder name")?
        .to_string_lossy()
        .into_owned();
    Ok(match configured {
        Some(dir) if dir.is_absolute() => dir.join(&name).join(slug(branch)),
        Some(dir) => root.join(dir).join(slug(branch)),
        None => root
            .parent()
            .ok_or("the repository has no parent folder")?
            .join(format!("{name}.worktrees"))
            .join(slug(branch)),
    })
}

/// Check a worktree path: absolute, no `..`, not there yet, and outside the
/// repository's working tree unless under the configured relative dir.
fn check_path(root: &Path, path: &Path, configured: Option<&Path>) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err("the worktree path must be absolute".into());
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err("the worktree path must not contain '.' or '..'".into());
    }
    if path.symlink_metadata().is_ok() {
        return Err(format!("{} already exists", path.display()));
    }
    // Resolve the deepest folder that exists, so a symlink can't hide where
    // the worktree really lands.
    let mut existing = path.parent().ok_or("the worktree path has no parent")?;
    let mut rest = vec![path.file_name().ok_or("the worktree path has no name")?];
    while existing.symlink_metadata().is_err() {
        rest.push(existing.file_name().ok_or("no existing parent folder")?);
        existing = existing.parent().ok_or("no existing parent folder")?;
    }
    let mut resolved =
        std::fs::canonicalize(existing).map_err(|e| format!("{}: {e}", existing.display()))?;
    if !resolved.is_dir() {
        return Err(format!("{} is not a folder", existing.display()));
    }
    for part in rest.into_iter().rev() {
        resolved.push(part);
    }
    let inside_allowed = configured.filter(|d| d.is_relative()).map(|d| root.join(d));
    if resolved.starts_with(root)
        && !inside_allowed.is_some_and(|allowed| resolved.starts_with(allowed))
    {
        return Err(format!(
            "{} is inside the repository's working tree (set [worktrees] dir to allow a folder there)",
            resolved.display()
        ));
    }
    Ok(resolved)
}

/// Create `spec.branch` from `spec.base` (or `dir`'s HEAD) and a worktree for
/// it, for the repository `dir` is in. `trusted`: the main repository is
/// trusted in perch (hooks may run).
pub fn create(
    dir: &Path,
    spec: &WorktreeSpec,
    configured: Option<&Path>,
    trusted_of: impl Fn(&Path) -> bool,
) -> Result<WorktreeMeta, String> {
    validate_branch(&spec.branch)?;
    let root = repo_root(dir)?;
    let trusted = trusted_of(&root);
    let base = match spec.base.as_deref() {
        Some(base) => {
            plain_name("base", base)?;
            git(
                &root,
                trusted,
                [
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &format!("{base}^{{commit}}"),
                ],
            )
            .map_err(|_| format!("base '{base}' is not a commit in this repository"))?
        }
        None => git(
            dir,
            trusted,
            ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
        )
        .map_err(|_| "the repository has no commit to branch from".to_string())?,
    };
    let wanted = match &spec.path {
        Some(path) => path.clone(),
        None => default_path(&root, &spec.branch, configured)?,
    };
    let path = check_path(&root, &wanted, configured)?;
    git(
        &root,
        trusted,
        [
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("-b"),
            OsStr::new(&spec.branch),
            OsStr::new("--"),
            path.as_os_str(),
            OsStr::new(&base),
        ],
    )?;
    let path = std::fs::canonicalize(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(WorktreeMeta {
        path,
        branch: spec.branch.clone(),
        repo: root,
        base,
    })
}

/// Why removing the worktree would lose work: uncommitted changes, untracked
/// files, or commits on its branch that no other branch or remote has.
pub fn unsafe_to_remove(meta: &WorktreeMeta, trusted: bool) -> Result<Option<String>, String> {
    let wt = &meta.path;
    if !wt.is_dir() {
        return Ok(None);
    }
    let status = git(
        wt,
        trusted,
        ["status", "--porcelain", "--untracked-files=normal"],
    )?;
    let changed = status.lines().filter(|l| !l.is_empty()).count();
    if changed > 0 {
        return Ok(Some(format!(
            "{} has {changed} uncommitted or untracked file(s)",
            wt.display()
        )));
    }
    let mut args = vec![
        "rev-list".to_string(),
        "--count".into(),
        "HEAD".into(),
        "--not".into(),
    ];
    // The branch checked out there now, which may not be the one perch made.
    // `--exclude` before `--branches` takes the name without `refs/heads/`.
    if let Ok(head) = git(wt, trusted, ["symbolic-ref", "--quiet", "HEAD"])
        && let Some(branch) = head.strip_prefix("refs/heads/")
    {
        args.push(format!("--exclude={branch}"));
    }
    args.extend(["--branches".into(), "--remotes".into()]);
    let unique: u64 = git(wt, trusted, &args)?
        .parse()
        .map_err(|_| "git rev-list gave no count".to_string())?;
    if unique > 0 {
        return Ok(Some(format!(
            "{} has {unique} commit(s) that no other branch or remote has",
            wt.display()
        )));
    }
    Ok(None)
}

/// Remove the worktree (never its branch). Without `force` it is refused
/// when `unsafe_to_remove` finds work, and git refuses it on its own too.
pub fn remove(meta: &WorktreeMeta, force: bool, trusted: bool) -> Result<(), String> {
    if !force && let Some(why) = unsafe_to_remove(meta, trusted)? {
        return Err(format!("{why}; keep it or remove it with force"));
    }
    let mut args = vec![OsStr::new("worktree"), OsStr::new("remove")];
    if force {
        args.push(OsStr::new("--force"));
    }
    args.push(OsStr::new("--"));
    args.push(meta.path.as_os_str());
    git(&meta.repo, trusted, args).map(drop)
}

impl Server {
    /// Create the worktree for `spec` in the repository `dir` is in and a
    /// workspace with one `preset` pane in it. Returns the workspace index.
    /// The worktree inherits trust only when the main repository is trusted.
    pub(super) fn new_worktree_workspace(
        &mut self,
        preset: &str,
        dir: &Path,
        spec: &WorktreeSpec,
        argv: Option<Vec<String>>,
        area: Rect,
    ) -> Result<usize, String> {
        if argv.is_some() {
            return Err("a worktree workspace starts a preset, not a command".into());
        }
        if self.cfg.preset(preset).is_none() {
            return Err(format!("no preset named '{preset}'"));
        }
        self.trust.reload();
        let configured = self.cfg.worktrees.dir.clone();
        let trust = &self.trust;
        let meta = create(dir, spec, configured.as_deref(), |root| {
            trust.contains(root)
        })?;
        let trusted = self.trust.contains(&meta.repo);
        let started = match trusted {
            true => self.trust.trust(&meta.path).map(drop),
            false => Ok(()),
        }
        .and_then(|()| {
            let r = inner(area);
            self.spawn(
                preset,
                Some(meta.path.clone()),
                r.height.max(10),
                r.width.max(20),
            )
        });
        let pane = match started {
            Ok(pane) => pane,
            Err(e) => {
                let _ = self.trust.untrust(&meta.path);
                let _ = remove(&meta, false, trusted);
                return Err(format!(
                    "{e} (worktree removed, branch {} kept)",
                    meta.branch
                ));
            }
        };
        let wi = self.add_workspace(pane, None, area);
        self.workspaces[wi].worktree = Some(meta);
        Ok(wi)
    }

    /// Where a new pane of workspace `wi` starts: in a worktree workspace,
    /// `cwd` if it lies inside the worktree, else the worktree itself.
    pub(super) fn in_worktree(&self, wi: usize, cwd: Option<PathBuf>) -> Option<PathBuf> {
        let Some(wt) = self.workspaces.get(wi).and_then(|w| w.worktree.as_ref()) else {
            return cwd;
        };
        cwd.and_then(|c| std::fs::canonicalize(c).ok())
            .filter(|c| c.starts_with(&wt.path))
            .or_else(|| Some(wt.path.clone()))
    }

    /// Close every pane of workspace `ws`, and with `remove_worktree` its
    /// worktree. Work that would be lost leaves the workspace open unless
    /// `force`; the branch always stays.
    pub(super) fn close_workspace(
        &mut self,
        ws: WorkspaceId,
        remove_worktree: bool,
        force: bool,
    ) -> Result<(), String> {
        let wi = self
            .workspaces
            .iter()
            .position(|w| w.id == ws)
            .ok_or_else(|| format!("no workspace {ws}"))?;
        let meta = match (remove_worktree, &self.workspaces[wi].worktree) {
            (false, _) => None,
            (true, Some(meta)) => Some(meta.clone()),
            (true, None) => return Err(format!("workspace {ws} has no worktree perch created")),
        };
        self.trust.reload();
        let trusted = meta.as_ref().is_some_and(|m| self.trust.contains(&m.repo));
        if let Some(meta) = &meta
            && !force
            && let Some(why) = unsafe_to_remove(meta, trusted)?
        {
            return Err(format!(
                "{why}. The workspace stays open: keep the worktree or force"
            ));
        }
        for pane in self.ws_panes(wi) {
            self.close_pane(pane);
        }
        let Some(meta) = meta else { return Ok(()) };
        let was_trusted = self.trust.contains(&meta.path);
        self.trust.untrust(&meta.path)?;
        remove(&meta, force, trusted).map_err(|e| {
            if was_trusted {
                let _ = self.trust.trust(&meta.path);
            }
            format!("workspace closed, worktree kept: {e}")
        })
    }

    /// `perch new --worktree`: like `Command::NewWorkspace` with a worktree.
    pub(super) fn new_worktree_request(
        &mut self,
        cwd: &Path,
        preset: Option<String>,
        spec: &WorktreeSpec,
    ) -> Value {
        if !cwd.is_absolute() {
            return json!({ "ok": false, "error": "cwd must be absolute" });
        }
        let preset = preset.unwrap_or_else(|| self.cfg.default_preset.clone());
        let area = self.nominal(self.active_workspace());
        match self.new_worktree_workspace(&preset, cwd, spec, None, area) {
            Ok(wi) => {
                let pane = self.workspaces[wi].focus;
                self.spawned(pane, wi, true, false);
                let ws = &self.workspaces[wi];
                json!({ "ok": true, "workspace": ws.id, "pane": pane, "worktree": ws.worktree })
            }
            Err(e) => json!({ "ok": false, "error": e }),
        }
    }

    /// The workspaces with a worktree perch created.
    pub(super) fn worktrees_json(&self) -> Value {
        let list: Vec<Value> = self
            .workspaces
            .iter()
            .filter_map(|w| {
                let wt = w.worktree.as_ref()?;
                let mut panes = vec![];
                w.root.panes(&mut panes);
                Some(json!({ "workspace": w.id, "panes": panes, "worktree": wt }))
            })
            .collect();
        json!({ "ok": true, "worktrees": list })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A repository with one commit in a fresh temp folder.
    pub fn repo(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::fs::canonicalize(super::super::agent_panes::tests::scratch(name)).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=perch",
                    "-c",
                    "user.email=perch@example.invalid",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README"), "hi\n").unwrap();
        run(&["add", "README"]);
        run(&["commit", "-q", "-m", "init"]);
        (dir, repo)
    }

    pub fn commit_in(dir: &Path, file: &str) {
        std::fs::write(dir.join(file), "change\n").unwrap();
        for args in [vec!["add", file], vec!["commit", "-q", "-m", file]] {
            let out = Command::new("git")
                .arg("-C")
                .arg(dir)
                .args([
                    "-c",
                    "user.name=perch",
                    "-c",
                    "user.email=perch@example.invalid",
                ])
                .args(&args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
        }
    }

    fn spec(branch: &str) -> WorktreeSpec {
        WorktreeSpec {
            branch: branch.into(),
            ..Default::default()
        }
    }

    #[test]
    fn branch_names_are_checked_by_git_and_never_read_as_options() {
        for good in ["feat/login", "fix-1", "a.b_c"] {
            assert!(validate_branch(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "-b",
            "--force",
            "--upload-pack=touch /tmp/x",
            "a..b",
            "a b",
            "a~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "a[",
            "a\\b",
            "@{-1}",
            "@",
            "HEAD",
            "x.lock",
            "/x",
            "x/",
            "a\nb",
            "a\0b",
            &"x".repeat(MAX_NAME + 1),
        ] {
            assert!(validate_branch(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn creates_next_to_the_repo_and_removes_only_clean_worktrees() {
        let (dir, repo) = repo("wt-create");
        let meta = create(&repo, &spec("feat/one"), None, |_| false).unwrap();
        assert_eq!(meta.path, dir.join("repo.worktrees/feat-one"));
        assert_eq!(meta.repo, repo);
        assert!(meta.path.join("README").is_file());
        // From inside the new worktree, the main repository is still the root.
        assert_eq!(repo_root(&meta.path).unwrap(), repo);
        // An existing branch or path is refused.
        assert!(create(&repo, &spec("feat/one"), None, |_| false).is_err());

        // A clean, fresh worktree is safe to remove.
        assert_eq!(unsafe_to_remove(&meta, false).unwrap(), None);

        // Untracked file: refused.
        std::fs::write(meta.path.join("new.txt"), "x").unwrap();
        let why = unsafe_to_remove(&meta, false).unwrap().unwrap();
        assert!(why.contains("uncommitted"), "{why}");
        assert!(remove(&meta, false, false).is_err());
        assert!(meta.path.is_dir());

        // Committed but on no other branch or remote: still refused.
        commit_in(&meta.path, "new.txt");
        let why = unsafe_to_remove(&meta, false).unwrap().unwrap();
        assert!(why.contains("1 commit"), "{why}");
        assert!(remove(&meta, false, false).is_err());
        assert!(meta.path.is_dir());

        // Forced: the worktree goes, the branch and its commit stay.
        remove(&meta, true, false).unwrap();
        assert!(!meta.path.exists());
        let tip = git(
            &repo,
            false,
            ["rev-parse", "--verify", "refs/heads/feat/one"],
        );
        assert!(tip.is_ok(), "the branch is kept");

        // Merged into main: nothing unique left, a plain remove works.
        let meta = create(&repo, &spec("feat/two"), None, |_| false).unwrap();
        commit_in(&meta.path, "two.txt");
        git(&repo, false, ["merge", "-q", "--ff-only", "feat/two"]).unwrap();
        assert_eq!(unsafe_to_remove(&meta, false).unwrap(), None);
        remove(&meta, false, false).unwrap();
        assert!(!meta.path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn paths_and_bases_are_validated() {
        let (dir, repo) = repo("wt-paths");
        let with = |path: &Path| WorktreeSpec {
            branch: "p".into(),
            base: None,
            path: Some(path.to_path_buf()),
        };
        // Inside the working tree, relative, with '..', or already there.
        for bad in [
            repo.join("inner"),
            PathBuf::from("rel/path"),
            dir.join("x/../y"),
            repo.clone(),
            dir.clone(),
        ] {
            assert!(
                create(&repo, &with(&bad), None, |_| false).is_err(),
                "{bad:?}"
            );
        }
        // A symlink pointing into the repository doesn't hide it.
        std::os::unix::fs::symlink(&repo, dir.join("link")).unwrap();
        let err = create(&repo, &with(&dir.join("link/inner")), None, |_| false).unwrap_err();
        assert!(err.contains("inside the repository"), "{err}");
        // A configured relative dir allows a folder inside.
        let meta = create(&repo, &spec("in"), Some(Path::new(".worktrees")), |_| false).unwrap();
        assert_eq!(meta.path, repo.join(".worktrees/in"));
        // An absolute configured dir: <dir>/<repo>/<branch>.
        let elsewhere = dir.join("trees");
        let meta = create(&repo, &spec("abs/x"), Some(&elsewhere), |_| false).unwrap();
        assert_eq!(meta.path, elsewhere.join("repo/abs-x"));
        // Explicit path outside.
        let meta = create(&repo, &with(&dir.join("mine")), None, |_| false).unwrap();
        assert_eq!(meta.path, dir.join("mine"));

        // Bases: a commit, never an option.
        let ok = WorktreeSpec {
            branch: "b1".into(),
            base: Some("main".into()),
            path: None,
        };
        assert!(create(&repo, &ok, None, |_| false).is_ok());
        for base in ["--all", "-h", "nope", "main\nx", "@{-1}x"] {
            let bad = WorktreeSpec {
                branch: "b2".into(),
                base: Some(base.into()),
                path: None,
            };
            assert!(create(&repo, &bad, None, |_| false).is_err(), "{base:?}");
        }
        // Not a repository.
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let err = create(&plain, &spec("x"), None, |_| false).unwrap_err();
        assert!(err.contains("not in a git repository"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn untrusted_repositories_run_no_hooks() {
        let (dir, repo) = repo("wt-hooks");
        let marker = dir.join("hook-ran");
        let hook = repo.join(".git/hooks/post-checkout");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        create(&repo, &spec("untrusted"), None, |_| false).unwrap();
        assert!(!marker.exists(), "hook ran in an untrusted repository");
        create(&repo, &spec("trusted"), None, |_| true).unwrap();
        assert!(marker.exists(), "hooks run when the repository is trusted");
        let _ = std::fs::remove_dir_all(dir);
    }

    mod workspaces {
        use super::*;
        use crate::layout::Split;
        use crate::proto::{Area, Command, Request};
        use crate::server::agent_panes::tests::Harness;

        const AREA: Area = Area {
            width: 100,
            height: 30,
        };

        fn new_ws(dir: &Path, branch: &str, preset: &str) -> Command {
            Command::NewWorkspace {
                preset: preset.into(),
                cwd_from: None,
                area: AREA,
                if_empty: false,
                cwd: Some(dir.to_path_buf()),
                argv: None,
                worktree: Some(spec(branch)),
            }
        }

        fn close(ws: WorkspaceId, remove_worktree: bool, force: bool) -> Command {
            Command::CloseWorkspace {
                ws,
                remove_worktree,
                force,
            }
        }

        #[test]
        fn panes_and_agents_of_a_worktree_workspace_start_in_it() {
            let mut h = Harness::new("wt-panes");
            let (dir, repo) = repo("wt-panes-repo");
            h.attach(1);
            // An agent workspace: the agent runs in the new worktree.
            h.server
                .command(1, new_ws(&repo, "task/a", "fake-agent"))
                .unwrap();
            let ws = h.server.workspaces.last().unwrap();
            let wt = ws.worktree.clone().expect("worktree in the workspace");
            assert_eq!(wt.path, dir.join("repo.worktrees/task-a"));
            assert_eq!(wt.branch, "task/a");
            let agent = ws.focus;
            assert_eq!(
                h.server.panes[&agent].cwd.as_deref(),
                Some(wt.path.as_path())
            );
            let meta = match h.server.state_message() {
                crate::proto::ServerMsg::State { workspaces, .. } => workspaces,
                _ => unreachable!(),
            };
            assert_eq!(meta.last().unwrap().worktree.as_ref(), Some(&wt));

            // A split, even from a pane that wandered off, starts in it too;
            // a folder inside the worktree is kept.
            h.server.panes.get_mut(&agent).unwrap().cwd = Some(dir.clone());
            let split = |h: &mut Harness| {
                h.server
                    .command(
                        1,
                        Command::Split {
                            pane: agent,
                            preset: "shell".into(),
                            split: Split::Horizontal,
                            rows: 10,
                            cols: 40,
                        },
                    )
                    .unwrap();
                *h.server.panes.keys().max().unwrap()
            };
            let shell = split(&mut h);
            assert_eq!(
                h.server.panes[&shell].cwd.as_deref(),
                Some(wt.path.as_path())
            );
            std::fs::create_dir_all(wt.path.join("sub")).unwrap();
            h.server.panes.get_mut(&agent).unwrap().cwd = Some(wt.path.join("sub"));
            let inner = split(&mut h);
            assert_eq!(h.server.panes[&inner].cwd, Some(wt.path.join("sub")));
            // `..` can't climb out.
            assert_eq!(
                h.server.in_worktree(
                    h.server.workspaces.len() - 1,
                    Some(wt.path.join("sub/../..")),
                ),
                Some(wt.path.clone())
            );
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn closing_keeps_or_removes_the_worktree_and_never_loses_work() {
            let mut h = Harness::new("wt-close");
            let (dir, repo) = repo("wt-close-repo");
            h.attach(1);
            h.server
                .command(1, new_ws(&repo, "dirty", "shell"))
                .unwrap();
            let ws = h.server.workspaces.last().unwrap().id;
            let wt = h
                .server
                .workspaces
                .last()
                .unwrap()
                .worktree
                .clone()
                .unwrap();
            std::fs::write(wt.path.join("work.txt"), "unsaved").unwrap();

            // Dirty: refused, and the workspace stays open.
            let err = h.server.command(1, close(ws, true, false)).unwrap_err();
            assert!(err.contains("uncommitted"), "{err}");
            assert!(h.server.workspaces.iter().any(|w| w.id == ws));
            assert!(wt.path.join("work.txt").is_file());

            // Keep: the workspace closes, the worktree stays.
            h.server.command(1, close(ws, false, false)).unwrap();
            assert!(!h.server.workspaces.iter().any(|w| w.id == ws));
            assert!(wt.path.join("work.txt").is_file());

            // A clean one goes with a plain remove; its branch stays.
            h.server
                .command(1, new_ws(&repo, "clean", "shell"))
                .unwrap();
            let ws = h.server.workspaces.last().unwrap().id;
            let clean = h
                .server
                .workspaces
                .last()
                .unwrap()
                .worktree
                .clone()
                .unwrap();
            h.server.command(1, close(ws, true, false)).unwrap();
            assert!(!clean.path.exists());
            assert!(git(&repo, false, ["rev-parse", "--verify", "refs/heads/clean"]).is_ok());

            // Unpushed commits: refused without force, removed with it.
            h.server
                .command(1, new_ws(&repo, "ahead", "shell"))
                .unwrap();
            let ws = h.server.workspaces.last().unwrap().id;
            let ahead = h
                .server
                .workspaces
                .last()
                .unwrap()
                .worktree
                .clone()
                .unwrap();
            commit_in(&ahead.path, "a.txt");
            let err = h.server.command(1, close(ws, true, false)).unwrap_err();
            assert!(err.contains("commit"), "{err}");
            h.server.command(1, close(ws, true, true)).unwrap();
            assert!(!ahead.path.exists());
            assert!(git(&repo, false, ["rev-parse", "--verify", "refs/heads/ahead"]).is_ok());

            // No worktree to remove.
            h.server
                .command(
                    1,
                    Command::NewWorkspace {
                        preset: "shell".into(),
                        cwd_from: None,
                        area: AREA,
                        if_empty: false,
                        cwd: Some(repo.clone()),
                        argv: None,
                        worktree: None,
                    },
                )
                .unwrap();
            let plain = h.server.workspaces.last().unwrap().id;
            assert!(h.server.command(1, close(plain, true, false)).is_err());
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn worktrees_are_refused_from_inside_a_pane_and_inherit_trust_only_from_the_repo() {
            let mut h = Harness::new("wt-trust");
            h.server.trust = Default::default();
            let (dir, repo) = repo("wt-trust-repo");
            h.attach_as(7, true);
            let err = h
                .server
                .command(7, new_ws(&repo, "inside", "shell"))
                .unwrap_err();
            assert!(err.contains("inside a perch pane"), "{err}");
            assert!(!dir.join("repo.worktrees").exists());
            for req in [
                Request::NewWorktree {
                    cwd: repo.clone(),
                    preset: None,
                    worktree: spec("x"),
                },
                Request::CloseWorkspace {
                    ws: 1,
                    remove_worktree: false,
                    force: false,
                },
            ] {
                assert!(req.refused_in_pane(), "{req:?}");
            }
            assert!(!Request::Worktrees.refused_in_pane());

            // Untrusted repository: the worktree isn't trusted either.
            h.attach(1);
            h.server
                .command(1, new_ws(&repo, "untrusted", "shell"))
                .unwrap();
            let wt = h
                .server
                .workspaces
                .last()
                .unwrap()
                .worktree
                .clone()
                .unwrap();
            assert!(!h.server.trust.contains(&wt.path));

            // Trusted repository: the worktree inherits it, until removed.
            h.server.trust.trust(&repo).unwrap();
            h.server
                .command(1, new_ws(&repo, "trusted", "shell"))
                .unwrap();
            let ws = h.server.workspaces.last().unwrap().id;
            let wt = h
                .server
                .workspaces
                .last()
                .unwrap()
                .worktree
                .clone()
                .unwrap();
            assert!(h.server.trust.contains(&wt.path));
            h.server.command(1, close(ws, true, false)).unwrap();
            assert!(!h.server.trust.folders_contain(&wt.path));

            // Through the control request, as `perch new --worktree` sends it.
            let v = h.server.request(Request::NewWorktree {
                cwd: repo.clone(),
                preset: None,
                worktree: spec("--upload-pack=x"),
            });
            assert_eq!(v["ok"], false);
            let v = h.server.request(Request::NewWorktree {
                cwd: repo.clone(),
                preset: None,
                worktree: spec("cli"),
            });
            assert_eq!(v["ok"], true, "{v}");
            assert_eq!(v["worktree"]["branch"], "cli");
            let listed = h.server.request(Request::Worktrees);
            assert_eq!(listed["worktrees"].as_array().unwrap().len(), 2, "{listed}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

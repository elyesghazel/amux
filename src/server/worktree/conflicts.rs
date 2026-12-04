//! An on-demand path overlap check for workspaces in linked worktrees (#43).

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::{MAX_OUTPUT, RUNS_CODE, Refused, Reply, Server, Step, git_command, run_git};
use crate::proto::{WorkspaceId, WorktreeMeta};

const MAX_WORKTREES: usize = 64;
const MAX_PATHS: usize = 8192;
const MAX_EXAMPLES: usize = 5;
const SCAN_TIME: Duration = Duration::from_secs(20);
const EXCLUDES_TIME: Duration = Duration::from_secs(5);

#[derive(Serialize)]
pub(super) struct WorkspaceReport {
    workspace: WorkspaceId,
    branch: String,
    shared_paths: usize,
    examples: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Server {
    pub(super) fn start_worktree_conflicts(&mut self, reply: Reply) {
        if self.worktree_conflicts_running {
            return self.deliver(
                reply,
                Err(Refused::other("a worktree scan is already running")),
            );
        }
        let workspaces: Vec<_> = self
            .workspaces
            .iter()
            .chain(self.archived_workspaces.values())
            .filter_map(|ws| Some((ws.id, ws.worktree.clone()?)))
            .take(MAX_WORKTREES + 1)
            .collect();
        if workspaces.len() > MAX_WORKTREES {
            return self.deliver(
                reply,
                Err(Refused::other("too many worktrees to scan (limit: 64)")),
            );
        }
        self.worktree_conflicts_running = true;
        // A panic must still answer, or no later scan could start.
        self.worktree_job(reply, move || {
            let scan = std::panic::catch_unwind(|| scan(workspaces));
            Step::Conflicts(scan.map_err(|_| "the worktree scan failed".into()))
        });
    }
}

fn scan(workspaces: Vec<(WorkspaceId, WorktreeMeta)>) -> Vec<WorkspaceReport> {
    let deadline = Instant::now() + SCAN_TIME;
    let excludes = global_excludes();
    let mut repos = BTreeMap::<PathBuf, Vec<_>>::new();
    for (ws, meta) in workspaces {
        repos.entry(meta.repo.clone()).or_default().push((ws, meta));
    }
    let mut reports = Vec::new();
    for group in repos.into_values() {
        let mut owners = BTreeMap::<Vec<u8>, Vec<usize>>::new();
        for (workspace, meta) in group {
            let error = match changed_paths(&meta, excludes.as_deref(), deadline) {
                Ok(paths) => {
                    for path in paths {
                        owners.entry(path).or_default().push(reports.len());
                    }
                    None
                }
                Err(error) => Some(super::super::visible(&error)),
            };
            reports.push(WorkspaceReport {
                workspace,
                branch: super::super::visible(&meta.branch),
                shared_paths: 0,
                examples: Vec::new(),
                error,
            });
        }
        for (path, workspaces) in owners.into_iter().filter(|(_, owners)| owners.len() > 1) {
            for ws in workspaces {
                let report = &mut reports[ws];
                report.shared_paths += 1;
                if report.examples.len() < MAX_EXAMPLES {
                    report.examples.push(display_path(&path));
                }
            }
        }
    }
    reports.sort_by_key(|report| report.workspace);
    reports
}

fn display_path(path: &[u8]) -> String {
    // Match on raw bytes. Escape non-UTF-8 names without conflating them.
    let text = match std::str::from_utf8(path) {
        Ok(path) => path.to_owned(),
        Err(_) => path.escape_ascii().to_string(),
    };
    let mut chars = text.chars();
    let mut display = super::super::visible(&chars.by_ref().take(240).collect::<String>());
    if chars.next().is_some() {
        display.push_str("...");
    }
    display
}

/// The user's global ignore file. The comparison runs without the global
/// config (it may declare filters), but ignored files must stay ignored.
pub(super) fn global_excludes() -> Option<String> {
    let args = [
        "config",
        "--global",
        "--includes",
        "--path",
        "core.excludesFile",
    ];
    let out = run_git(git_command(Path::new("/"), false), args, EXCLUDES_TIME).ok()?;
    let path = String::from_utf8(out.stdout).ok()?;
    let path = path.trim_end_matches('\n');
    (out.code == Some(0) && !path.is_empty()).then(|| format!("core.excludesFile={path}"))
}

/// The folder under `<common>/worktrees` that the main repository keeps for
/// the linked worktree at `path`.
pub(super) fn admin_dir(common: &Path, path: &Path) -> Result<PathBuf, String> {
    let gone = || "the folder no longer belongs to the tracked worktree".to_string();
    for entry in std::fs::read_dir(common.join("worktrees")).map_err(|_| gone())? {
        let admin = entry.map_err(|_| gone())?.path();
        let file = admin.join("gitdir");
        if !file
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() < 8192)
        {
            continue;
        }
        let Ok(mut bytes) = std::fs::read(file) else {
            continue;
        };
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
        }
        // Absolute, or relative to the entry (`worktree.useRelativePaths`).
        let named = admin.join(OsStr::from_bytes(&bytes));
        let named = named
            .parent()
            .and_then(|dir| std::fs::canonicalize(dir).ok());
        if named.as_deref() == Some(path) && bytes.ends_with(b"/.git") {
            return Ok(admin);
        }
    }
    Err(gone())
}

fn changed_paths(
    meta: &WorktreeMeta,
    excludes: Option<&str>,
    deadline: Instant,
) -> Result<BTreeSet<Vec<u8>>, String> {
    let path = &meta.path;
    if std::fs::canonicalize(path).ok().as_ref() != Some(path)
        || !path
            .join(".git")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file())
    {
        return Err("the linked worktree is missing or moved".into());
    }
    // The `.git` file lies in the worktree, where its agent can swap it for
    // one naming another repository (and its filters) between two git runs.
    // Pin every run to the entry the main repository keeps instead.
    let common = meta.repo.join(".git");
    let admin = admin_dir(&common, path)?;
    let git = |args: &[&str]| {
        let mut cmd = git_command(path, false);
        cmd.env("GIT_DIR", &admin)
            .env("GIT_COMMON_DIR", &common)
            .env("GIT_WORK_TREE", path);
        cmd.env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_LAZY_FETCH", "1")
            .args([
                "-c",
                "protocol.allow=never",
                "-c",
                "protocol.ext.allow=never",
                "-c",
                "protocol.file.allow=never",
                "-c",
                "core.untrackedCache=false",
            ]);
        if let Some(excludes) = excludes {
            cmd.args(["-c", excludes]);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("the scan time limit was reached".into());
        }
        run_git(cmd, args, remaining)
    };
    let stdout = |args: &[&str]| {
        let out = git(args)?;
        if out.code != Some(0) {
            return Err(format!(
                "git {} failed: {}",
                args[0],
                super::last_line(&out.stderr)
            ));
        }
        if out.stdout.len() as u64 > MAX_OUTPUT {
            return Err(format!("git {} exceeded the scan output limit", args[0]));
        }
        Ok(out.stdout)
    };

    // Status can invoke clean filters. Refuse them and config includes in
    // both local and worktree configuration, even in a trusted repository.
    let config = git(&[
        "config",
        "--no-includes",
        "--name-only",
        "--get-regexp",
        RUNS_CODE,
    ])?;
    match config.code {
        Some(1) => {}
        Some(0) => return Err("the repository config declares a filter or include".into()),
        _ => return Err("cannot check the repository config".into()),
    }

    if !matches!(meta.base.len(), 40 | 64) || !meta.base.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the worktree has no valid recorded base commit".into());
    }
    // After a rebase onto (or a merge of) the main checkout's branch, its
    // commits are not this worktree's changes: compare from the newer point.
    let mut base = meta.base.clone();
    let shared = git(&["merge-base", "HEAD", "main-worktree/HEAD"])?;
    if shared.code == Some(0) {
        let shared = String::from_utf8_lossy(&shared.stdout).trim().to_string();
        if git(&["merge-base", "--is-ancestor", &base, &shared])?.code == Some(0) {
            base = shared;
        }
    }
    let committed = stdout(&[
        "diff-tree",
        "-r",
        "--no-commit-id",
        "--name-only",
        "-z",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=none",
        &base,
        "HEAD",
        "--",
    ])?;
    let uncommitted = stdout(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--no-renames",
        "--untracked-files=all",
        "--ignore-submodules=dirty",
        "--no-ahead-behind",
    ])?;
    let committed = records(&committed)?;
    let uncommitted = records(&uncommitted)?.map(|record| {
        record
            .get(3..)
            .filter(|path| !path.is_empty())
            .ok_or("git status returned an invalid path")
    });
    let mut paths = BTreeSet::new();
    for path in committed.map(Ok).chain(uncommitted) {
        paths.insert(path?.to_vec());
        if paths.len() > MAX_PATHS {
            return Err("the worktree exceeds the changed-path limit (8192)".into());
        }
    }
    Ok(paths)
}

fn records(output: &[u8]) -> Result<impl Iterator<Item = &[u8]>, String> {
    if !output.is_empty() && !output.ends_with(b"\0") {
        return Err("git returned an incomplete path list".into());
    }
    Ok(output
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::super::create;
    use super::super::tests::{commit_in, repo, sh_git};
    use super::*;
    use crate::proto::WorktreeSpec;
    use crate::server::trust::TrustedFolders;

    fn worktree(repo: &Path, ws: WorkspaceId, branch: &str) -> (WorkspaceId, WorktreeMeta) {
        let spec = WorktreeSpec {
            branch: branch.into(),
            ..Default::default()
        };
        let created = create(repo, &spec, None, &TrustedFolders::default()).unwrap();
        (ws, created.meta)
    }

    fn flagged(report: &WorkspaceReport) -> (usize, Vec<&str>) {
        assert_eq!(report.error, None, "workspace {}", report.workspace);
        let examples = report.examples.iter().map(String::as_str).collect();
        (report.shared_paths, examples)
    }

    #[test]
    fn flags_every_worktree_that_touches_a_shared_path() {
        let (dir, main) = repo("wt-conflicts");
        let (other_dir, other) = repo("wt-conflicts-other");
        let committed = worktree(&main, 1, "committed");
        let dirty = worktree(&main, 2, "dirty");
        let apart = worktree(&main, 3, "apart");
        let elsewhere = worktree(&other, 4, "elsewhere");
        commit_in(&committed.1.path, "shared name.txt");
        std::fs::write(dirty.1.path.join("shared name.txt"), "untracked\n").unwrap();
        std::fs::write(committed.1.path.join("README"), "unstaged\n").unwrap();
        std::fs::remove_file(dirty.1.path.join("README")).unwrap();
        commit_in(&apart.1.path, "own");
        // The same path in another repository is not the same file.
        commit_in(&elsewhere.1.path, "own");

        let index = main.join(".git/worktrees/dirty/index");
        let before = std::fs::read(&index).unwrap();
        let all = vec![committed, dirty.clone(), apart, elsewhere];
        let reports = scan(all);
        for report in &reports[..2] {
            assert_eq!(flagged(report), (2, vec!["README", "shared name.txt"]));
        }
        assert_eq!(flagged(&reports[2]), (0, vec![]));
        assert_eq!(flagged(&reports[3]), (0, vec![]));
        assert_eq!(std::fs::read(&index).unwrap(), before);
        assert_eq!(
            sh_git(&dirty.1.path, &["status", "--porcelain"])
                .lines()
                .count(),
            2
        );
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(other_dir);
    }

    #[test]
    fn commits_taken_from_the_main_branch_are_not_a_worktrees_changes() {
        let (dir, main) = repo("wt-conflicts-rebase");
        let one = worktree(&main, 1, "one");
        let two = worktree(&main, 2, "two");
        commit_in(&main, "upstream");
        commit_in(&one.1.path, "first");
        commit_in(&two.1.path, "second");
        sh_git(&one.1.path, &["rebase", "-q", "main"]);
        sh_git(&two.1.path, &["merge", "-q", "--no-edit", "main"]);
        for report in scan(vec![one.clone(), two.clone()]) {
            assert_eq!(flagged(&report), (0, vec![]));
        }
        // Their own changes to the same path still count afterwards.
        commit_in(&one.1.path, "both");
        commit_in(&two.1.path, "both");
        for report in scan(vec![one, two]) {
            assert_eq!(flagged(&report), (1, vec!["both"]));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_worktree_that_cannot_be_compared_says_so_and_runs_nothing() {
        let (dir, main) = repo("wt-conflicts-filter");
        let one = worktree(&main, 1, "one");
        let gone = worktree(&main, 2, "gone");
        std::fs::remove_dir_all(&gone.1.path).unwrap();
        let ran = dir.join("ran");
        let clean = format!("touch {}; cat", ran.display());
        sh_git(&main, &["config", "filter.x.clean", &clean]);
        std::fs::write(one.1.path.join(".gitattributes"), "* filter=x\n").unwrap();
        std::fs::write(one.1.path.join("README"), "changed\n").unwrap();
        let reports = scan(vec![one, gone]);
        assert!(reports[0].error.as_ref().unwrap().contains("filter"));
        assert!(reports[1].error.as_ref().unwrap().contains("missing"));
        assert!(!ran.exists(), "the repository's filter ran");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_swapped_git_file_never_changes_which_repository_git_reads() {
        let (dir, main) = repo("wt-conflicts-swap");
        let (evil_dir, evil) = repo("wt-conflicts-evil");
        let one = worktree(&main, 1, "one");
        let ran = dir.join("ran");
        let clean = format!("touch {}; cat", ran.display());
        sh_git(&evil, &["config", "filter.x.clean", &clean]);
        let swapped = format!("gitdir: {}\n", evil.join(".git").display());
        std::fs::write(one.1.path.join(".git"), swapped).unwrap();
        std::fs::write(one.1.path.join(".gitattributes"), "* filter=x\n").unwrap();
        std::fs::write(one.1.path.join("README"), "changed\n").unwrap();
        let reports = scan(vec![one]);
        // Compared against the tracked repository: these two files, no filter.
        assert_eq!(reports[0].error, None);
        assert!(!ran.exists(), "a filter of the named repository ran");
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(evil_dir);
    }

    #[test]
    fn long_and_hostile_names_are_shortened_and_made_visible() {
        assert_eq!(
            display_path(b"a\x1b[2J\nb"),
            super::super::super::visible("a\x1b[2J\nb")
        );
        assert!(!display_path(b"a\x1b[2J\nb").contains(['\x1b', '\n']));
        assert!(!display_path(b"\xff\x1b").contains('\x1b'));
        assert!(display_path(&[b'x'; 500]).len() < 260);
    }
}

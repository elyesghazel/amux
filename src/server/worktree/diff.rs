//! The workspace diff panel (#41): uncommitted changes of a git workspace,
//! hunk staging, unstaging and reverting, and line comments sent to the
//! workspace's agent as a prompt.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::conflicts::{admin_dir, global_excludes};
use super::{
    MAX_OUTPUT, RUNS_CODE, Refused, Reply, Server, Step, git_command, last_line, run_git_input,
};
use crate::layout::PaneId;
use crate::proto::{HunkAction, WorkspaceId};

/// Files listed at most; the rest are counted.
const MAX_FILES: usize = 300;
/// Files whose hunks are read; later ones are listed without them.
const MAX_DIFFED: usize = 150;
/// A file's diff larger than this is listed without hunks.
const MAX_FILE_DIFF: usize = 256 * 1024;
/// All hunk text of one answer.
const MAX_TOTAL: usize = 4 << 20;
const DIFF_TIME: Duration = Duration::from_secs(20);
/// Longest comment and quoted code sent to an agent.
const MAX_COMMENT: usize = 8000;
const MAX_QUOTE: usize = 2000;

/// Where git runs for a workspace, settled on the actor.
#[derive(Clone)]
pub(super) struct Target {
    dir: PathBuf,
    /// The main repository of a linked worktree perch created: git is pinned
    /// to the entry it keeps, not the `.git` file an agent could swap.
    repo: Option<PathBuf>,
    trusted: bool,
}

/// Diff scans running now, over all workspaces.
static RUNNING: AtomicUsize = AtomicUsize::new(0);
const MAX_RUNNING: usize = 2;
const BUSY: &str = "another diff is still being read: try again in a moment";

/// Counts a running scan until dropped.
struct Slot;

impl Slot {
    fn take() -> Option<Self> {
        if RUNNING.fetch_add(1, Ordering::SeqCst) >= MAX_RUNNING {
            RUNNING.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Slot)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Target {
    #[allow(clippy::too_many_arguments)]
    fn git(
        &self,
        net: bool,
        env: &[(&str, String)],
        admin: Option<&Path>,
        excludes: Option<&str>,
        args: &[&[u8]],
        input: Option<Vec<u8>>,
        deadline: Instant,
    ) -> Result<super::GitOut, String> {
        let mut cmd: Command = git_command(&self.dir, self.trusted);
        match (&self.repo, admin) {
            (Some(repo), Some(admin)) => {
                cmd.env("GIT_DIR", admin)
                    .env("GIT_COMMON_DIR", repo.join(".git"))
                    .env("GIT_WORK_TREE", &self.dir);
            }
            // The folder's own `.git` folder and the folder itself, never
            // what a `.git` file or `core.worktree` there points at.
            _ => {
                cmd.env("GIT_DIR", self.dir.join(".git"))
                    .env("GIT_WORK_TREE", &self.dir);
            }
        }
        if !self.trusted {
            // An untrusted repository gets no help from the user's own
            // config either: no aliases, drivers or pagers from it. Files
            // the user ignores everywhere stay ignored.
            cmd.env("GIT_CONFIG_SYSTEM", "/dev/null")
                .env("GIT_CONFIG_GLOBAL", "/dev/null");
            if let Some(excludes) = excludes {
                cmd.args(["-c", excludes]);
            }
        }
        // No transport at all: a repository's own `protocol.*.allow` or a
        // promisor remote must not make git fetch (or run `ext::`). A push
        // (#83, trusted folders only) keeps the user's transports but never
        // `ext::`.
        cmd.env("GIT_NO_LAZY_FETCH", "1")
            .args(["-c", "protocol.ext.allow=never"]);
        for (k, v) in env {
            cmd.env(k, v);
        }
        if net {
            // No prompt can hold a push until its time runs out.
            cmd.env("SSH_ASKPASS_REQUIRE", "never")
                .env("GCM_INTERACTIVE", "never");
        } else {
            cmd.env("GIT_ALLOW_PROTOCOL", "none").args([
                "-c",
                "protocol.allow=never",
                "-c",
                "protocol.file.allow=never",
            ]);
        }
        cmd.args([
            "-c",
            "core.quotePath=false",
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.mnemonicPrefix=false",
            "--literal-pathspecs",
            "--no-pager",
        ]);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("the diff took too long".into());
        }
        let args: Vec<&std::ffi::OsStr> = args
            .iter()
            .map(|a| std::ffi::OsStr::from_bytes(a))
            .collect();
        run_git_input(cmd, args, remaining, input)
    }
}

/// A git session in one workspace: pinned, checked, with a time limit.
struct Repo {
    target: Target,
    /// Transports allowed (a push).
    net: bool,
    /// More environment for git (a push's ssh command).
    env: Vec<(&'static str, String)>,
    admin: Option<PathBuf>,
    excludes: Option<String>,
    deadline: Instant,
}

impl Repo {
    fn open(target: Target) -> Result<Self, String> {
        let deadline = Instant::now() + DIFF_TIME;
        let admin = match &target.repo {
            Some(repo) => {
                if std::fs::canonicalize(&target.dir).ok().as_ref() != Some(&target.dir) {
                    return Err("the linked worktree is missing or moved".into());
                }
                Some(admin_dir(&repo.join(".git"), &target.dir)?)
            }
            None => {
                let real = std::fs::canonicalize(&target.dir).ok().as_ref() == Some(&target.dir);
                let git_dir = target.dir.join(".git").symlink_metadata();
                if !real || !git_dir.is_ok_and(|m| m.is_dir()) {
                    return Err("the folder's .git is not a repository folder of its own".into());
                }
                None
            }
        };
        let excludes = (!target.trusted).then(global_excludes).flatten();
        let repo = Self {
            target,
            net: false,
            env: Vec::new(),
            admin,
            excludes,
            deadline,
        };
        if !repo.target.trusted {
            // Diff, apply and add can run clean filters: refuse a repository
            // whose own config declares one (or an include) until trusted.
            let out = repo.raw(
                &[
                    b"config",
                    b"--no-includes",
                    b"--name-only",
                    b"--get-regexp",
                    RUNS_CODE.as_bytes(),
                ],
                None,
            )?;
            match out.code {
                Some(1) => {}
                Some(0) => {
                    return Err("the repository's own config declares a filter or include; trust the folder in perch to see its diff".into());
                }
                _ => {
                    return Err(format!(
                        "cannot read the repository config: {}",
                        last_line(&out.stderr)
                    ));
                }
            }
        }
        Ok(repo)
    }

    fn raw(&self, args: &[&[u8]], input: Option<Vec<u8>>) -> Result<super::GitOut, String> {
        self.target.git(
            self.net,
            &self.env,
            self.admin.as_deref(),
            self.excludes.as_deref(),
            args,
            input,
            self.deadline,
        )
    }

    /// stdout of a run that must exit with one of `ok`.
    fn out(&self, args: &[&[u8]], ok: &[i32]) -> Result<Vec<u8>, String> {
        let out = self.raw(args, None)?;
        if !out.code.is_some_and(|c| ok.contains(&c)) {
            return Err(format!(
                "git {} failed: {}",
                String::from_utf8_lossy(args[0]),
                last_line(&out.stderr)
            ));
        }
        if out.stdout.len() as u64 > MAX_OUTPUT {
            return Err(format!(
                "git {} gave too much output",
                String::from_utf8_lossy(args[0])
            ));
        }
        Ok(out.stdout)
    }

    /// `git status`: (index, worktree, path) per changed or untracked file.
    fn status(&self) -> Result<Vec<(u8, u8, Vec<u8>)>, String> {
        let out = self.out(
            &[
                b"status",
                b"--porcelain=v1",
                b"-z",
                b"--no-renames",
                b"--untracked-files=all",
                b"--ignore-submodules=all",
                b"--no-ahead-behind",
            ],
            &[0],
        )?;
        if !out.is_empty() && !out.ends_with(b"\0") {
            return Err("git returned an incomplete file list".into());
        }
        out.split(|b| *b == 0)
            .filter(|r| !r.is_empty())
            .map(|r| match r {
                [x, y, b' ', path @ ..] if !path.is_empty() => Ok((*x, *y, path.to_vec())),
                _ => Err("git status returned an invalid record".into()),
            })
            .collect()
    }

    /// The patch of one file: staged (index vs HEAD), unstaged (file vs
    /// index), or of an untracked file against nothing.
    /// None when it is larger than `MAX_FILE_DIFF`, or an untracked entry
    /// is no plain file or link (a FIFO would block the read).
    fn file_diff(&self, path: &[u8], kind: Kind) -> Result<Option<Vec<u8>>, String> {
        if kind == Kind::Untracked {
            let meta = self
                .target
                .dir
                .join(std::ffi::OsStr::from_bytes(path))
                .symlink_metadata();
            let fine = meta
                .is_ok_and(|m| (m.is_file() || m.is_symlink()) && m.len() <= MAX_FILE_DIFF as u64);
            if !fine {
                return Ok(None);
            }
        }
        let common: [&[u8]; 6] = [
            b"--no-color",
            b"--no-ext-diff",
            b"--no-textconv",
            b"--no-renames",
            b"--ignore-submodules=all",
            b"-U3",
        ];
        let mut args: Vec<&[u8]> = vec![b"diff"];
        args.extend(common);
        match kind {
            Kind::Staged => args.extend([b"--cached" as &[u8], b"--", path]),
            Kind::Unstaged => args.extend([b"--" as &[u8], path]),
            Kind::Untracked => args.extend([b"--no-index" as &[u8], b"--", b"/dev/null", path]),
        }
        // `--no-index` exits 1 when the files differ.
        let ok: &[i32] = match kind {
            Kind::Untracked => &[0, 1],
            _ => &[0],
        };
        let out = self.raw(&args, None)?;
        if !out.code.is_some_and(|c| ok.contains(&c)) {
            return Err(format!("git diff failed: {}", last_line(&out.stderr)));
        }
        Ok((out.stdout.len() <= MAX_FILE_DIFF).then_some(out.stdout))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Staged,
    Unstaged,
    Untracked,
}

/// A file patch cut into its header and hunks (each with its `@@` line and
/// a trailing newline). None when there is no text hunk (binary, mode only).
struct Patch {
    header: String,
    hunks: Vec<String>,
}

fn split_patch(bytes: &[u8]) -> Option<Patch> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut header = String::new();
    let mut hunks: Vec<String> = Vec::new();
    for line in text.split_inclusive('\n') {
        if line.starts_with("@@ ") {
            hunks.push(String::new());
        }
        match hunks.last_mut() {
            Some(h) => h.push_str(line),
            None => header.push_str(line),
        }
    }
    if hunks.is_empty() || !text.ends_with('\n') {
        return None;
    }
    Some(Patch { header, hunks })
}

fn status_name(x: u8, y: u8) -> &'static str {
    match (x, y) {
        (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D') => "conflict",
        (b'?', b'?') => "untracked",
        (b'A', _) => "added",
        (b'D', _) | (_, b'D') => "deleted",
        _ => "modified",
    }
}

fn hunks_json(repo: &Repo, path: &[u8], kind: Kind, total: &mut usize) -> Result<Value, String> {
    let Some(bytes) = repo.file_diff(path, kind)? else {
        return Ok(json!({ "too_large": true }));
    };
    if bytes.is_empty() {
        return Ok(Value::Null);
    }
    if bytes.len() > MAX_FILE_DIFF || *total + bytes.len() > MAX_TOTAL {
        return Ok(json!({ "too_large": true }));
    }
    match split_patch(&bytes) {
        Some(p) => {
            *total += bytes.len();
            Ok(json!({ "hunks": p.hunks }))
        }
        None => Ok(json!({ "binary": true })),
    }
}

/// The diff panel's view of a workspace.
fn snapshot(target: Target) -> Result<Value, String> {
    let repo = Repo::open(target)?;
    let status = repo.status()?;
    let count = status.len();
    let mut total = 0;
    let mut files = Vec::new();
    for (i, (x, y, path)) in status.into_iter().take(MAX_FILES).enumerate() {
        let Ok(name) = std::str::from_utf8(&path) else {
            files.push(json!({ "path": path.escape_ascii().to_string(), "status": status_name(x, y), "unreadable_name": true }));
            continue;
        };
        let mut file = json!({ "path": name, "status": status_name(x, y) });
        if i < MAX_DIFFED && status_name(x, y) != "conflict" {
            if (x, y) == (b'?', b'?') {
                file["untracked"] = hunks_json(&repo, &path, Kind::Untracked, &mut total)?;
            } else {
                if x != b' ' {
                    file["staged"] = hunks_json(&repo, &path, Kind::Staged, &mut total)?;
                }
                if y != b' ' {
                    file["unstaged"] = hunks_json(&repo, &path, Kind::Unstaged, &mut total)?;
                }
            }
        }
        files.push(file);
    }
    Ok(json!({
        "ok": true,
        "dir": repo.target.dir,
        "trusted": repo.target.trusted,
        "files": files,
        "more_files": count.saturating_sub(MAX_FILES),
    }))
}

/// Stage, unstage or revert the hunk whose text is `hunk`, if `path` still
/// has it; or add the untracked file `path`.
fn apply(target: Target, path: String, action: HunkAction, hunk: String) -> Result<Value, String> {
    if path.is_empty() || path.starts_with('/') || path.contains('\0') {
        return Err("invalid path".into());
    }
    let repo = Repo::open(target)?;
    // Only a file git lists as changed: the path names nothing else.
    let Some((x, y, _)) = repo
        .status()?
        .into_iter()
        .find(|(_, _, p)| p == path.as_bytes())
    else {
        return Err(format!(
            "{} has no uncommitted changes",
            crate::server::agent::visible(&path)
        ));
    };
    let untracked = (x, y) == (b'?', b'?');
    if action == HunkAction::StageFile {
        if !untracked {
            return Err("only an untracked file is staged whole".into());
        }
        repo.out(&[b"add", b"--", path.as_bytes()], &[0])?;
        return Ok(json!({ "ok": true }));
    }
    if untracked {
        return Err("stage the untracked file whole".into());
    }
    let kind = match action {
        HunkAction::Unstage => Kind::Staged,
        _ => Kind::Unstaged,
    };
    let bytes = repo
        .file_diff(path.as_bytes(), kind)?
        .ok_or("the file's diff is too large to change hunk by hunk")?;
    let patch = split_patch(&bytes).ok_or("the file has no text hunks")?;
    if !patch.hunks.contains(&hunk) {
        return Err("the file changed since the diff was shown: refresh and try again".into());
    }
    let input = format!("{}{hunk}", patch.header).into_bytes();
    let args: &[&[u8]] = match action {
        HunkAction::Stage => &[b"apply", b"--cached", b"--whitespace=nowarn", b"-"],
        HunkAction::Unstage => &[b"apply", b"--cached", b"-R", b"--whitespace=nowarn", b"-"],
        _ => &[b"apply", b"-R", b"--whitespace=nowarn", b"-"],
    };
    let out = repo.raw(args, Some(input))?;
    if out.code != Some(0) {
        return Err(format!("git apply failed: {}", last_line(&out.stderr)));
    }
    Ok(json!({ "ok": true }))
}

/// The prompt a diff comment becomes.
fn comment_prompt(path: &str, line: Option<u32>, quote: &str, text: &str) -> String {
    let at = match line {
        Some(n) => format!(" line {n}"),
        None => String::new(),
    };
    let mut prompt = format!("Review comment on `{path}`{at}:\n");
    if !quote.trim().is_empty() {
        // Longer than any run of backticks in the quote, so it can't close.
        let mut run = 0;
        let mut longest = 0;
        for c in quote.chars() {
            run = if c == '`' { run + 1 } else { 0 };
            longest = longest.max(run);
        }
        let fence = "`".repeat(longest.max(2) + 1);
        prompt.push_str(&format!(
            "{fence}\n{}\n{fence}\n",
            quote.trim_end_matches('\n')
        ));
    }
    prompt.push_str(text.trim());
    prompt
}

impl Server {
    /// Where the diff of workspace `ws` comes from: its worktree, else the
    /// git repository of its focused pane or any other.
    fn diff_target(&mut self, ws: WorkspaceId) -> Result<Target, String> {
        let wi = self
            .workspaces
            .iter()
            .position(|w| w.id == ws)
            .ok_or_else(|| format!("no workspace {ws}"))?;
        self.trust.reload();
        if let Some(wt) = &self.workspaces[wi].worktree {
            return Ok(Target {
                dir: wt.path.clone(),
                repo: Some(wt.repo.clone()),
                trusted: self.trust.contains(&wt.path),
            });
        }
        let focus = self.workspaces[wi].focus;
        let mut panes = self.ws_panes(wi);
        panes.sort_by_key(|p| *p != focus);
        let dir = panes
            .into_iter()
            .find_map(|p| self.panes.get(&p).and_then(|p| p.project.clone()))
            .ok_or_else(|| format!("workspace {ws} is not in a git repository"))?;
        Ok(Target {
            trusted: self.trust.contains(&dir),
            dir,
            repo: None,
        })
    }

    pub(super) fn start_workspace_diff(&mut self, ws: WorkspaceId, reply: Reply) {
        match self.diff_target(ws) {
            Ok(target) => match Slot::take() {
                Some(slot) => self.worktree_job(reply, move || {
                    let diff = snapshot(target);
                    drop(slot);
                    Step::Diff(diff)
                }),
                None => self.deliver(reply, Err(Refused::other(BUSY))),
            },
            Err(e) => self.deliver(reply, Err(Refused::other(e))),
        }
    }

    pub(super) fn start_diff_hunk(
        &mut self,
        ws: WorkspaceId,
        path: String,
        action: HunkAction,
        hunk: String,
        reply: Reply,
    ) {
        if hunk.len() > MAX_FILE_DIFF {
            return self.deliver(reply, Err(Refused::other("hunk too large")));
        }
        match self.diff_target(ws) {
            Ok(target) => match Slot::take() {
                Some(slot) => self.worktree_job(reply, move || {
                    let done = apply(target, path, action, hunk);
                    drop(slot);
                    Step::Diff(done)
                }),
                None => self.deliver(reply, Err(Refused::other(BUSY))),
            },
            Err(e) => self.deliver(reply, Err(Refused::other(e))),
        }
    }

    /// Send a comment on a diff line to the workspace's agent: `pane`, else
    /// the focused agent pane, else its first one.
    pub(in crate::server) fn diff_comment(
        &mut self,
        ws: WorkspaceId,
        path: &str,
        line: Option<u32>,
        quote: &str,
        text: &str,
        pane: Option<PaneId>,
    ) -> Result<Value, String> {
        if text.trim().is_empty() {
            return Err("empty comment".into());
        }
        if text.len() > MAX_COMMENT || quote.len() > MAX_QUOTE || path.len() > 4096 {
            return Err("comment too long".into());
        }
        if path.is_empty() || path.contains(['\n', '\r', '`', '\0']) {
            return Err("invalid path".into());
        }
        let wi = self
            .workspaces
            .iter()
            .position(|w| w.id == ws)
            .ok_or_else(|| format!("no workspace {ws}"))?;
        let focus = self.workspaces[wi].focus;
        let mut panes: Vec<PaneId> = self
            .ws_panes(wi)
            .into_iter()
            .filter(|p| self.panes.get(p).is_some_and(|p| p.agent.is_some()))
            .collect();
        panes.sort_by_key(|p| *p != focus);
        let target = match pane {
            Some(p) if panes.contains(&p) => p,
            Some(p) => return Err(format!("pane {p} is not an agent in workspace {ws}")),
            None => *panes
                .first()
                .ok_or_else(|| format!("workspace {ws} has no agent to send the comment to"))?,
        };
        self.user_agent_prompt(target, &comment_prompt(path, line, quote, text))?;
        Ok(json!({ "ok": true, "pane": target }))
    }
}

mod ship;

#[cfg(test)]
mod tests;

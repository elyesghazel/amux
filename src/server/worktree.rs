//! A git worktree and branch per workspace (#40).
//!
//! git always runs as an argument vector, never through a shell, with `--`
//! before user-supplied paths, names refused when they start with `-`,
//! `GIT_*` cleared, and a time limit after which its process group is
//! killed. It runs on a worker thread whose result comes back to the actor as
//! a `ServerEvent::Worktree`, so a slow checkout or hook never stalls the
//! daemon.
//!
//! For a repository not trusted in perch, hooks and `core.fsmonitor` are off,
//! and perch runs no checkout or status there at all when the repository's own
//! config (local, or per worktree) sets a filter driver or an include, which
//! git would run or read. Other repository config is not inspected. A
//! worktree is never removed while it has uncommitted, untracked or ignored
//! files, or commits on a detached HEAD that no branch or remote has, unless
//! forced; its branch is never deleted.

mod conflicts;
mod diff;

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use serde_json::{Value, json};

use super::state::{IN_PANE, IN_PANE_WORKTREE, Server};
use super::trust::TrustedFolders;
use super::{ClientId, ServerEvent};
use crate::layout::inner;
use crate::proto::{Command as Cmd, Request, ServerMsg, WorkspaceId, WorktreeMeta, WorktreeSpec};

/// Longest branch or base name accepted.
const MAX_NAME: usize = 200;
/// How long one git command may run before its process group is killed.
const GIT_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the control socket waits for a worktree answer (several git
/// commands, each with its own limit).
pub(super) const ANSWER_WITHIN: Duration = Duration::from_secs(600);
/// Most output read from one git stream; the rest is drained and dropped.
const MAX_OUTPUT: u64 = 1 << 20;
/// Repository config that makes git run a command (filter drivers) or read
/// another file (includes) during checkout or status.
const RUNS_CODE: &str = r"^(filter|include|includeif)\.";

struct GitOut {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: String,
}

fn last_line(text: &str) -> String {
    text.trim()
        .lines()
        .last()
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect()
}

fn git_command(dir: &Path, trusted: bool) -> Command {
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
    cmd
}

/// Run git in its own process group; kill the group after `timeout`.
fn run_git<I, S>(cmd: Command, args: I, timeout: Duration) -> Result<GitOut, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_git_input(cmd, args, timeout, None)
}

/// `run_git` with `input` on git's stdin.
fn run_git_input<I, S>(
    mut cmd: Command,
    args: I,
    timeout: Duration,
    input: Option<Vec<u8>>,
) -> Result<GitOut, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
    let what = args
        .first()
        .map_or_else(String::new, |a| a.to_string_lossy().into_owned());
    let mut child = cmd
        .args(&args)
        .stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run git: {e}"))?;
    let group = child.id() as libc::pid_t;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            use std::io::Write;
            let _ = stdin.write_all(&input);
        });
    }
    let kill = || {
        // SAFETY: signals the process group git leads; no memory is touched.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    };
    let (tx, rx) = mpsc::channel();
    let streams: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|s| Box::new(s) as _),
        child.stderr.take().map(|s| Box::new(s) as _),
    ];
    for (i, stream) in streams.into_iter().enumerate() {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut stream) = stream {
                let _ = (&mut stream).take(MAX_OUTPUT + 1).read_to_end(&mut buf);
                let _ = std::io::copy(&mut stream, &mut std::io::sink());
            }
            let _ = tx.send((i, buf));
        });
    }
    drop(tx);
    let deadline = Instant::now() + timeout;
    let timed_out = || {
        format!(
            "git {what} took longer than {}s and was stopped",
            timeout.as_secs_f32()
        )
    };
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                kill();
                let _ = child.wait();
                return Err(timed_out());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => {
                kill();
                let _ = child.wait();
                return Err(format!("waiting for git: {e}"));
            }
        }
    };
    let mut out = [Vec::new(), Vec::new()];
    for _ in 0..2 {
        // A process git started (a hook) may still hold the pipes open.
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((i, buf)) => out[i] = buf,
            Err(_) => {
                kill();
                return Err(timed_out());
            }
        }
    }
    let [stdout, stderr] = out;
    Ok(GitOut {
        code: status.code(),
        stdout,
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// Run git in `dir` and return its trimmed stdout, or its stderr as the error.
pub(super) fn git<I, S>(dir: &Path, trusted: bool, args: I) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    git_for(dir, trusted, args, GIT_TIMEOUT)
}

pub(super) fn git_for<I, S>(
    dir: &Path,
    trusted: bool,
    args: I,
    timeout: Duration,
) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let out = run_git(git_command(dir, trusted), args, timeout)?;
    if out.code == Some(0) {
        return Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string());
    }
    Err(match last_line(&out.stderr) {
        line if !line.is_empty() => line,
        _ => format!("git failed ({:?})", out.code),
    })
}

/// Why perch won't run git in the untrusted repository `dir`: its own config
/// (local, or for this worktree) sets a filter driver or an include.
fn config_refusal(dir: &Path) -> Result<Option<String>, String> {
    let mut found = vec![];
    for scope in ["--local", "--worktree"] {
        let out = run_git(
            git_command(dir, false),
            ["config", scope, "--name-only", "--get-regexp", RUNS_CODE],
            GIT_TIMEOUT,
        )?;
        match out.code {
            Some(0) => found.extend(
                String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::to_string),
            ),
            // Nothing matched.
            Some(1) => {}
            // Several worktrees without `extensions.worktreeConfig`: there is
            // no per-worktree config to read.
            _ if scope == "--worktree" && out.stderr.contains("worktreeConfig") => {}
            _ => {
                return Err(format!(
                    "cannot read the repository's config: {}",
                    last_line(&out.stderr)
                ));
            }
        }
    }
    found.sort();
    found.dedup();
    if found.is_empty() {
        return Ok(None);
    }
    let more = if found.len() > 3 { ", ..." } else { "" };
    Ok(Some(format!(
        "the repository's own config sets {}{more}, which git would run or read; perch runs no \
         checkout or status there until the repository is trusted in perch",
        found[..found.len().min(3)].join(", ")
    )))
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

fn is_dot_git(c: Component) -> bool {
    c.as_os_str().eq_ignore_ascii_case(".git")
}

/// Where the worktree for `branch` of `root` goes.
fn default_path(root: &Path, branch: &str, configured: Option<&Path>) -> Result<PathBuf, String> {
    let name = root
        .file_name()
        .ok_or("the repository has no folder name")?
        .to_string_lossy()
        .into_owned();
    Ok(match configured {
        Some(dir) if dir.is_absolute() => dir.join(&name).join(slug(branch)),
        Some(dir) => {
            if dir
                .components()
                .any(|c| matches!(c, Component::ParentDir) || is_dot_git(c))
            {
                return Err(format!(
                    "[worktrees] dir {} must stay inside the working tree, outside .git and without '..'",
                    dir.display()
                ));
            }
            root.join(dir).join(slug(branch))
        }
        None => root
            .parent()
            .ok_or("the repository has no parent folder")?
            .join(format!("{name}.worktrees"))
            .join(slug(branch)),
    })
}

/// Check a worktree path: absolute, no `..`, not there yet, never inside
/// `.git`, and outside the repository's working tree unless under the
/// configured relative dir. Returns it resolved.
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
    if resolved.starts_with(root) && resolved.components().any(is_dot_git) {
        return Err(format!(
            "{} is inside the repository's .git folder",
            resolved.display()
        ));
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

/// A checked worktree, before git creates it.
pub struct Plan {
    root: PathBuf,
    /// Resolved; `add` checks git put it there.
    path: PathBuf,
    branch: String,
    base: String,
    /// The main repository is trusted in perch: its hooks may run.
    trusted: bool,
    /// The new worktree may be trusted too: the repository is, and the base
    /// is its `HEAD` or a local branch.
    inherit: bool,
}

/// Check everything about `spec` for the repository `dir` is in.
pub fn plan(
    dir: &Path,
    spec: &WorktreeSpec,
    configured: Option<&Path>,
    trust: &TrustedFolders,
) -> Result<Plan, String> {
    validate_branch(&spec.branch)?;
    let root = repo_root(dir)?;
    let trusted = trust.contains(&root);
    if !trusted && let Some(why) = config_refusal(&root)? {
        return Err(why);
    }
    let (base, local) = match spec.base.as_deref() {
        Some(base) => {
            plain_name("base", base)?;
            let sha = git(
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
            .map_err(|_| format!("base '{base}' is not a commit in this repository"))?;
            // Some git versions echo `--end-of-options` here; only a single
            // `refs/heads/...` answer is a local branch.
            let full = git(
                &root,
                trusted,
                [
                    "rev-parse",
                    "--symbolic-full-name",
                    "--end-of-options",
                    base,
                ],
            )
            .unwrap_or_default();
            let refs: Vec<&str> = full.lines().filter(|l| l.starts_with("refs/")).collect();
            let local = matches!(refs[..], [r] if r.starts_with("refs/heads/"));
            (sha, local)
        }
        None => (
            git(
                dir,
                trusted,
                ["rev-parse", "--verify", "--quiet", "HEAD^{commit}"],
            )
            .map_err(|_| "the repository has no commit to branch from".to_string())?,
            true,
        ),
    };
    let wanted = match &spec.path {
        Some(path) => path.clone(),
        None => default_path(&root, &spec.branch, configured)?,
    };
    let path = check_path(&root, &wanted, configured)?;
    Ok(Plan {
        root,
        path,
        branch: spec.branch.clone(),
        base,
        trusted,
        inherit: trusted && local,
    })
}

/// A worktree git created.
pub struct Created {
    pub meta: WorktreeMeta,
    pub trusted: bool,
    pub inherit: bool,
}

/// Create the branch and worktree `plan` describes. If the folder no longer
/// resolves where it was checked (a symlink appeared in a parent), the new
/// worktree is removed again and it fails.
pub fn add(plan: Plan) -> Result<Created, String> {
    git(
        &plan.root,
        plan.trusted,
        [
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("-b"),
            OsStr::new(&plan.branch),
            OsStr::new("--"),
            plan.path.as_os_str(),
            OsStr::new(&plan.base),
        ],
    )?;
    let created =
        std::fs::canonicalize(&plan.path).map_err(|e| format!("{}: {e}", plan.path.display()))?;
    if created != plan.path {
        let undone = git(
            &plan.root,
            plan.trusted,
            [
                OsStr::new("worktree"),
                OsStr::new("remove"),
                OsStr::new("--force"),
                OsStr::new("--"),
                created.as_os_str(),
            ],
        );
        return Err(format!(
            "{} moved to {} while it was created (a symlink changed under it); {}, branch {} kept",
            plan.path.display(),
            created.display(),
            match undone {
                Ok(_) => "removed it again".to_string(),
                Err(e) => format!("could not remove it again: {e}"),
            },
            plan.branch
        ));
    }
    Ok(Created {
        meta: WorktreeMeta {
            path: created,
            branch: plan.branch,
            repo: plan.root,
            base: plan.base,
        },
        trusted: plan.trusted,
        inherit: plan.inherit,
    })
}

/// `plan` and `add`.
pub fn create(
    dir: &Path,
    spec: &WorktreeSpec,
    configured: Option<&Path>,
    trust: &TrustedFolders,
) -> Result<Created, String> {
    add(plan(dir, spec, configured, trust)?)
}

/// What removing a worktree would lose.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Check {
    /// Work that would be lost: refuse without force.
    pub work_loss: Option<String>,
    /// Worth saying, but nothing is lost (commits stay on the branch).
    pub note: Option<String>,
}

/// Check the worktree for uncommitted, untracked or ignored files and for
/// commits on a detached HEAD that no branch or remote has. Commits on a
/// branch stay with the branch. An `Err` means it could not be checked.
pub fn check(meta: &WorktreeMeta, trusted: bool) -> Result<Check, String> {
    let wt = &meta.path;
    if wt.symlink_metadata().is_err() {
        // Already gone: nothing to lose, `remove` prunes git's record.
        return Ok(Check::default());
    }
    if !trusted && let Some(why) = config_refusal(wt)? {
        return Err(format!("{why}. Remove it with force to skip the check"));
    }
    let work_loss = |why: String| {
        Ok(Check {
            work_loss: Some(format!("{}: {why}", wt.display())),
            note: None,
        })
    };
    let status = git(
        wt,
        trusted,
        ["status", "--porcelain", "--untracked-files=normal"],
    )?;
    let changed = status.lines().filter(|l| !l.is_empty()).count();
    if changed > 0 {
        return work_loss(format!("{changed} uncommitted or untracked file(s)"));
    }
    let ignored = git(
        wt,
        trusted,
        [
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
        ],
    )?;
    let ignored: Vec<&str> = ignored.lines().filter(|l| !l.is_empty()).collect();
    if !ignored.is_empty() {
        let more = if ignored.len() > 3 { ", ..." } else { "" };
        return work_loss(format!(
            "{} ignored file(s) would be deleted ({}{more})",
            ignored.len(),
            ignored[..ignored.len().min(3)].join(", ")
        ));
    }
    let count = |args: &[String]| -> Result<u64, String> {
        git(wt, trusted, args)?
            .parse()
            .map_err(|_| "git rev-list gave no count".to_string())
    };
    let mut args: Vec<String> = ["rev-list", "--count", "HEAD", "--not"]
        .map(String::from)
        .into();
    let head = git(wt, trusted, ["symbolic-ref", "--quiet", "HEAD"]).ok();
    match head.as_deref().and_then(|h| h.strip_prefix("refs/heads/")) {
        // On a branch: the branch is never deleted, so its commits stay.
        // `--exclude` before `--branches` takes the name without `refs/heads/`.
        Some(branch) => {
            args.extend([format!("--exclude={branch}"), "--branches".into()]);
            args.push("--remotes".into());
            let unique = count(&args)?;
            Ok(Check {
                work_loss: None,
                note: (unique > 0).then(|| format!("{unique} commit(s) stay on branch {branch}")),
            })
        }
        None => {
            args.extend(["--branches".into(), "--remotes".into()]);
            match count(&args)? {
                0 => Ok(Check::default()),
                unique => work_loss(format!(
                    "HEAD is detached with {unique} commit(s) that no branch or remote has"
                )),
            }
        }
    }
}

/// Why a worktree command was refused. `work_loss`: removing it would lose
/// work, so a client may offer to force it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub error: String,
    pub work_loss: bool,
}

impl Refused {
    pub fn other(error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            work_loss: false,
        }
    }

    fn work_loss(error: String) -> Self {
        Self {
            error,
            work_loss: true,
        }
    }
}

/// Remove the worktree (never its branch). Without `force` it is refused
/// when `check` finds work or can't check, and git refuses a dirty one on its
/// own too. A folder already gone is pruned from git's list. Returns a note.
pub fn remove(meta: &WorktreeMeta, force: bool, trusted: bool) -> Result<Option<String>, Refused> {
    if meta.path.symlink_metadata().is_err() {
        git(&meta.repo, trusted, ["worktree", "prune"]).map_err(Refused::other)?;
        return Ok(Some(format!(
            "{} was already gone; git's record of it was pruned",
            meta.path.display()
        )));
    }
    let note = match force {
        true => None,
        false => {
            let check = check(meta, trusted).map_err(Refused::other)?;
            if let Some(why) = check.work_loss {
                return Err(Refused::work_loss(why));
            }
            check.note
        }
    };
    let mut args = vec![OsStr::new("worktree"), OsStr::new("remove")];
    if force {
        args.push(OsStr::new("--force"));
    }
    args.push(OsStr::new("--"));
    args.push(meta.path.as_os_str());
    git(&meta.repo, trusted, args).map_err(Refused::other)?;
    Ok(note)
}

/// Where the answer to a worktree command or request goes.
pub(super) enum Reply {
    /// A `cmd` of an attached client.
    Cmd(ClientId, u64),
    /// A `request` of an attached client.
    Req(ClientId, u64),
    /// A control-socket request.
    Socket(Sender<Value>),
    #[cfg(test)]
    Test(Sender<Result<Value, Refused>>),
}

/// A worktree step a worker thread finished, back on the actor.
pub(super) struct Job {
    reply: Reply,
    step: Step,
}

enum Step {
    Created {
        client: Option<ClientId>,
        preset: String,
        area: Rect,
        result: Result<Created, String>,
    },
    Checked {
        ws: WorkspaceId,
        meta: WorktreeMeta,
        trusted: bool,
        result: Result<Check, String>,
    },
    Removed {
        meta: WorktreeMeta,
        was_trusted: bool,
        result: Result<Option<String>, Refused>,
    },
    Conflicts(Result<Vec<conflicts::WorkspaceReport>, String>),
    Diff(Result<Value, String>),
    RolledBack {
        error: String,
    },
}

/// Requests answered by a worker thread, through `Server::answer`.
pub(super) fn is_async(req: &Request) -> bool {
    matches!(
        req,
        Request::NewWorktree { .. }
            | Request::CloseWorkspace { .. }
            | Request::WorktreeConflicts
            | Request::WorkspaceDiff { .. }
            | Request::DiffHunk { .. }
            | Request::WorkspaceGit { .. }
            | Request::WorkspaceCommit { .. }
            | Request::WorkspacePush { .. }
            | Request::WorkspacePr { .. }
            | Request::WorkspacePrCreate { .. }
            | Request::AgentFiles { .. }
    )
}

/// The refusal for a request from inside a pane.
pub(super) fn in_pane_error(req: &Request) -> &'static str {
    match req {
        Request::WorktreeConflicts => "run perch worktree conflicts from outside perch panes",
        Request::WorkspaceDiff { .. } | Request::DiffHunk { .. } | Request::DiffComment { .. } => {
            "the diff panel is for clients outside perch's panes"
        }
        Request::AgentFiles { .. } => IN_PANE,
        Request::WorkspaceGit { .. }
        | Request::WorkspaceCommit { .. }
        | Request::WorkspacePush { .. }
        | Request::WorkspacePr { .. }
        | Request::WorkspacePrCreate { .. } => {
            "commit, push and PR are for clients outside perch's panes"
        }
        _ if is_async(req) => IN_PANE_WORKTREE,
        _ => IN_PANE,
    }
}

fn reply_json(outcome: &Result<Value, Refused>) -> Value {
    match outcome {
        Ok(v) => v.clone(),
        Err(r) if r.work_loss => json!({ "ok": false, "error": r.error, "refusal": "work_loss" }),
        Err(r) => json!({ "ok": false, "error": r.error }),
    }
}

impl Server {
    fn worktree_job(&self, reply: Reply, work: impl FnOnce() -> Step + Send + 'static) {
        let events = self.events.clone();
        std::thread::spawn(move || {
            let step = work();
            let _ = events.send(ServerEvent::Worktree(Box::new(Job { reply, step })));
        });
    }

    /// Answer a worktree command or request. A work-loss refusal of a `cmd`
    /// is an `Ok` reply `{ok:false, refusal:"work_loss", error}`, so a client
    /// can offer to force it; other refusals are an `Err`.
    pub(super) fn deliver(&mut self, reply: Reply, outcome: Result<Value, Refused>) {
        match reply {
            Reply::Cmd(client, id) => {
                let result = match outcome {
                    Err(r) if !r.work_loss => Err(r.error),
                    outcome => Ok(reply_json(&outcome)),
                };
                self.send_to(client, ServerMsg::Reply { id, result });
            }
            Reply::Req(client, id) => {
                let result = Ok(reply_json(&outcome));
                self.send_to(client, ServerMsg::Reply { id, result });
            }
            Reply::Socket(tx) => {
                let _ = tx.send(reply_json(&outcome));
            }
            #[cfg(test)]
            Reply::Test(tx) => {
                let _ = tx.send(outcome);
            }
        }
    }

    /// A `cmd` from `client`: worktree commands are answered later, through
    /// a worker thread; everything else now.
    pub(super) fn client_cmd(&mut self, client: ClientId, id: u64, command: Cmd) {
        if let Some(command) = self.worktree_cmd(client, command, Reply::Cmd(client, id)) {
            let fork = matches!(command, Cmd::AgentFork { .. });
            let result = self.command(client, command).map(|()| {
                if fork {
                    json!(self.focused)
                } else {
                    Value::Null
                }
            });
            self.send_to(client, ServerMsg::Reply { id, result });
        }
    }

    /// Start `command` if it is a worktree command (and answer `reply` when
    /// done); hand anything else back.
    pub(super) fn worktree_cmd(
        &mut self,
        client: ClientId,
        command: Cmd,
        reply: Reply,
    ) -> Option<Cmd> {
        match command {
            Cmd::NewWorkspace {
                preset,
                cwd_from,
                area,
                if_empty,
                cwd,
                argv,
                worktree: Some(spec),
            } => {
                if self.client_in_pane(client) {
                    self.deliver(reply, Err(Refused::other(IN_PANE_WORKTREE)));
                } else if if_empty && !self.workspaces.is_empty() {
                    self.deliver(reply, Ok(Value::Null));
                } else {
                    // The repository is the given folder or the pane's, never
                    // the daemon's own.
                    match cwd.or_else(|| self.pane_cwd(cwd_from)) {
                        Some(dir) => self.start_new_worktree(
                            Some(client),
                            preset,
                            dir,
                            spec,
                            argv,
                            area.into(),
                            reply,
                        ),
                        None => self.deliver(
                            reply,
                            Err(Refused::other(
                                "a worktree needs a folder in a git repository",
                            )),
                        ),
                    }
                }
                None
            }
            Cmd::CloseWorkspace {
                ws,
                remove_worktree,
                force,
            } => {
                if remove_worktree && self.client_in_pane(client) {
                    self.deliver(reply, Err(Refused::other(IN_PANE_WORKTREE)));
                } else {
                    self.start_close_workspace(ws, remove_worktree, force, reply);
                }
                None
            }
            command => Some(command),
        }
    }

    /// Answer a request: worktree ones through a worker thread, the rest now.
    /// The caller has already refused requests from inside a pane.
    pub(super) fn answer(&mut self, req: Request, reply: Reply) {
        match req {
            Request::NewWorktree {
                cwd,
                preset,
                worktree,
            } => {
                if !cwd.is_absolute() {
                    return self.deliver(reply, Err(Refused::other("cwd must be absolute")));
                }
                let preset = preset.unwrap_or_else(|| self.cfg.default_preset.clone());
                let area = self.nominal(self.active_workspace());
                self.start_new_worktree(None, preset, cwd, worktree, None, area, reply);
            }
            Request::CloseWorkspace {
                ws,
                remove_worktree,
                force,
            } => self.start_close_workspace(ws, remove_worktree, force, reply),
            Request::WorktreeConflicts => self.start_worktree_conflicts(reply),
            Request::WorkspaceDiff { ws } => self.start_workspace_diff(ws, reply),
            Request::DiffHunk {
                ws,
                path,
                action,
                hunk,
            } => self.start_diff_hunk(ws, path, action, hunk, reply),
            Request::WorkspaceGit { ws } => self.start_workspace_git(ws, reply),
            Request::WorkspaceCommit { ws, message, all } => {
                self.start_workspace_commit(ws, message, all, reply)
            }
            Request::WorkspacePush {
                ws,
                lease,
                dropping,
            } => self.start_workspace_push(ws, lease, dropping, reply),
            Request::WorkspacePr { ws } => self.start_workspace_pr(ws, reply),
            Request::WorkspacePrCreate {
                ws,
                title,
                body,
                base,
                draft,
            } => self.start_workspace_pr_create(ws, title, body, base, draft, reply),
            // The walk reads the disk, so it runs off the daemon's loop.
            Request::AgentFiles { pane, query } => match self.agent_files_root(pane) {
                Ok(root) => match super::composer::Walk::take() {
                    Some(slot) => self.worktree_job(reply, move || {
                        let files = super::composer::search(&root, &query);
                        drop(slot);
                        Step::Diff(files.map(|files| json!({ "ok": true, "files": files })))
                    }),
                    None => {
                        self.deliver(reply, Err(Refused::other("too many file searches running")))
                    }
                },
                Err(e) => self.deliver(reply, Err(Refused::other(&e))),
            },
            req => {
                let v = self.request(req);
                self.deliver(reply, Ok(v));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_new_worktree(
        &mut self,
        client: Option<ClientId>,
        preset: String,
        dir: PathBuf,
        spec: WorktreeSpec,
        argv: Option<Vec<String>>,
        area: Rect,
        reply: Reply,
    ) {
        if argv.is_some() {
            let e = "a worktree workspace starts a preset, not a command";
            return self.deliver(reply, Err(Refused::other(e)));
        }
        if self.cfg.preset(&preset).is_none() {
            let e = format!("no preset named '{preset}'");
            return self.deliver(reply, Err(Refused::other(e)));
        }
        self.trust.reload();
        let trust = self.trust.clone();
        let configured = self.cfg.worktrees.dir.clone();
        self.worktree_job(reply, move || Step::Created {
            client,
            preset,
            area,
            result: create(&dir, &spec, configured.as_deref(), &trust),
        });
    }

    fn start_close_workspace(
        &mut self,
        ws: WorkspaceId,
        remove_worktree: bool,
        force: bool,
        reply: Reply,
    ) {
        let Some(wi) = self.workspaces.iter().position(|w| w.id == ws) else {
            return self.deliver(reply, Err(Refused::other(format!("no workspace {ws}"))));
        };
        if !remove_worktree {
            for pane in self.ws_panes(wi) {
                self.close_pane(pane);
            }
            return self.deliver(reply, Ok(json!({ "ok": true })));
        }
        let Some(meta) = self.workspaces[wi].worktree.clone() else {
            let e = format!("workspace {ws} has no worktree perch created");
            return self.deliver(reply, Err(Refused::other(e)));
        };
        let archived = self.archived_in(ws, &meta.path);
        if archived > 0 {
            let e = format!(
                "{archived} archived thread(s) work in this worktree: restore and close them first, or keep the worktree"
            );
            return self.deliver(reply, Err(Refused::other(e)));
        }
        self.trust.reload();
        let trusted = self.trust.contains(&meta.repo);
        if force {
            return self.close_and_remove(ws, meta, trusted, true, reply);
        }
        // Checked before any pane closes, so a refusal leaves the workspace.
        self.worktree_job(reply, move || {
            let result = check(&meta, trusted);
            Step::Checked {
                ws,
                meta,
                trusted,
                result,
            }
        });
    }

    /// Close the workspace's panes (if it is still open), then remove its
    /// worktree on a worker; `remove` checks again once nothing runs there.
    fn close_and_remove(
        &mut self,
        ws: WorkspaceId,
        meta: WorktreeMeta,
        trusted: bool,
        force: bool,
        reply: Reply,
    ) {
        if let Some(wi) = self.workspaces.iter().position(|w| w.id == ws) {
            for pane in self.ws_panes(wi) {
                self.close_pane(pane);
            }
        }
        let was_trusted = self.trust.contains(&meta.path);
        if let Err(e) = self.trust.untrust(&meta.path) {
            let e = format!("workspace closed, worktree kept: {e}");
            return self.deliver(reply, Err(Refused::other(e)));
        }
        self.worktree_job(reply, move || {
            let result = remove(&meta, force, trusted);
            Step::Removed {
                meta,
                was_trusted,
                result,
            }
        });
    }

    /// A worker finished a step.
    pub(super) fn worktree_done(&mut self, job: Job) {
        let Job { reply, step } = job;
        match step {
            Step::Created {
                client,
                preset,
                area,
                result,
            } => match result {
                Ok(created) => self.created(client, &preset, area, created, reply),
                Err(e) => self.deliver(reply, Err(Refused::other(e))),
            },
            Step::Checked {
                ws,
                meta,
                trusted,
                result,
            } => match result {
                Err(e) => {
                    let e = format!("{e}. The workspace stays open");
                    self.deliver(reply, Err(Refused::other(e)));
                }
                Ok(Check {
                    work_loss: Some(why),
                    ..
                }) => {
                    let e = format!(
                        "{why}. The workspace stays open: keep the worktree or remove it anyway"
                    );
                    self.deliver(reply, Err(Refused::work_loss(e)));
                }
                Ok(_) => self.close_and_remove(ws, meta, trusted, false, reply),
            },
            Step::Removed {
                meta,
                was_trusted,
                result,
            } => match result {
                Ok(note) => {
                    let _ = self.trust.prune_worktrees();
                    let mut v = json!({ "ok": true, "removed": true });
                    if let Some(note) = note {
                        v["note"] = note.into();
                    }
                    self.deliver(reply, Ok(v));
                }
                Err(r) => {
                    if was_trusted {
                        let _ = self.trust.trust_worktree(&meta.path, &meta.repo);
                    }
                    let error = format!("workspace closed, worktree kept: {}", r.error);
                    self.deliver(reply, Err(Refused { error, ..r }));
                }
            },
            Step::Conflicts(scan) => {
                self.worktree_conflicts_running = false;
                let outcome = scan
                    .map(|workspaces| json!({ "ok": true, "workspaces": workspaces }))
                    .map_err(|error: String| Refused::other(&error));
                self.deliver(reply, outcome);
            }
            Step::Diff(result) => self.deliver(reply, result.map_err(|e| Refused::other(&e))),
            Step::RolledBack { error } => self.deliver(reply, Err(Refused::other(error))),
        }
    }

    /// The worktree exists: trust it if it inherits trust, start its first
    /// pane and its workspace. If the pane can't start, remove it again.
    fn created(
        &mut self,
        client: Option<ClientId>,
        preset: &str,
        area: Rect,
        created: Created,
        reply: Reply,
    ) {
        let Created {
            meta,
            trusted,
            inherit,
        } = created;
        let started = match inherit {
            true => self.trust.trust_worktree(&meta.path, &meta.repo).map(drop),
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
        match started {
            Ok(pane) => {
                let wi = self.add_workspace(pane, None, area);
                self.workspaces[wi].worktree = Some(meta);
                if let Some(client) = client {
                    self.own(client, pane);
                }
                self.spawned(pane, wi, true, false);
                let ws = &self.workspaces[wi];
                let v = json!({
                    "ok": true,
                    "workspace": ws.id,
                    "pane": pane,
                    "worktree": ws.worktree,
                    "trusted": inherit,
                });
                self.deliver(reply, Ok(v));
            }
            Err(e) => {
                let _ = self.trust.untrust(&meta.path);
                self.worktree_job(reply, move || {
                    let error = match remove(&meta, false, trusted) {
                        Ok(_) => format!("{e} (worktree removed, branch {} kept)", meta.branch),
                        Err(r) => format!(
                            "{e} (worktree {} kept: {}; branch {} kept)",
                            meta.path.display(),
                            r.error,
                            meta.branch
                        ),
                    };
                    Step::RolledBack { error }
                });
            }
        }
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

    /// The repository of `pane` and whether it is trusted in perch, for the
    /// new-worktree form. Reads files only, runs no git.
    pub(super) fn worktree_info(&mut self, pane: crate::layout::PaneId) -> Value {
        let Some(repo) = self.panes.get(&pane).and_then(|p| p.project.clone()) else {
            return json!({ "ok": false, "error": format!("pane {pane} is not in a git repository") });
        };
        self.trust.reload();
        let trusted = self.trust.contains(&repo);
        json!({ "ok": true, "repo": repo, "trusted": trusted })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// Run git for a test, with an identity; panics on failure.
    pub fn sh_git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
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
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    }

    /// A repository with one commit in a fresh temp folder.
    pub fn repo(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::fs::canonicalize(super::super::agent_panes::tests::scratch(name)).unwrap();
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        sh_git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README"), "hi\n").unwrap();
        sh_git(&repo, &["add", "README"]);
        sh_git(&repo, &["commit", "-q", "-m", "init"]);
        (dir, repo)
    }

    pub fn commit_in(dir: &Path, file: &str) {
        std::fs::write(dir.join(file), "change\n").unwrap();
        sh_git(dir, &["add", file]);
        sh_git(dir, &["commit", "-q", "-m", file]);
    }

    fn spec(branch: &str) -> WorktreeSpec {
        WorktreeSpec {
            branch: branch.into(),
            ..Default::default()
        }
    }

    fn based(branch: &str, base: &str) -> WorktreeSpec {
        WorktreeSpec {
            branch: branch.into(),
            base: Some(base.into()),
            path: None,
        }
    }

    fn untrusted() -> TrustedFolders {
        TrustedFolders::default()
    }

    fn trusting(dir: &Path) -> TrustedFolders {
        let mut trust = TrustedFolders::default();
        trust.trust(dir).unwrap();
        trust
    }

    fn hook(repo: &Path, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let hook = repo.join(".git/hooks").join(name);
        std::fs::write(&hook, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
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
        let meta = create(&repo, &spec("feat/one"), None, &untrusted())
            .unwrap()
            .meta;
        assert_eq!(meta.path, dir.join("repo.worktrees/feat-one"));
        assert_eq!(meta.repo, repo);
        assert!(meta.path.join("README").is_file());
        // From inside the new worktree, the main repository is still the root.
        assert_eq!(repo_root(&meta.path).unwrap(), repo);
        // An existing branch or path is refused.
        assert!(create(&repo, &spec("feat/one"), None, &untrusted()).is_err());

        // A clean, fresh worktree is safe to remove.
        assert_eq!(check(&meta, false).unwrap(), Check::default());

        // Untracked file: refused as work loss.
        std::fs::write(meta.path.join("new.txt"), "x").unwrap();
        let why = check(&meta, false).unwrap().work_loss.unwrap();
        assert!(why.contains("uncommitted"), "{why}");
        let refused = remove(&meta, false, false).unwrap_err();
        assert!(refused.work_loss, "{refused:?}");
        assert!(meta.path.is_dir());

        // Forced: the worktree goes, the branch stays.
        remove(&meta, true, false).unwrap();
        assert!(!meta.path.exists());
        sh_git(&repo, &["rev-parse", "--verify", "refs/heads/feat/one"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn commits_on_a_branch_stay_and_only_detached_commits_block_removal() {
        let (dir, repo) = repo("wt-commits");
        // Committed on its branch: nothing is lost, the branch keeps them.
        let meta = create(&repo, &spec("ahead"), None, &untrusted())
            .unwrap()
            .meta;
        commit_in(&meta.path, "a.txt");
        let found = check(&meta, false).unwrap();
        assert_eq!(found.work_loss, None);
        assert_eq!(
            found.note.as_deref(),
            Some("1 commit(s) stay on branch ahead")
        );
        let note = remove(&meta, false, false).unwrap();
        assert_eq!(note.as_deref(), Some("1 commit(s) stay on branch ahead"));
        assert!(!meta.path.exists());
        sh_git(&repo, &["rev-parse", "--verify", "refs/heads/ahead"]);

        // A commit on a detached HEAD is on no branch: refused.
        let meta = create(&repo, &spec("detach"), None, &untrusted())
            .unwrap()
            .meta;
        sh_git(&meta.path, &["checkout", "-q", "--detach"]);
        commit_in(&meta.path, "d.txt");
        let why = check(&meta, false).unwrap().work_loss.unwrap();
        assert!(why.contains("detached with 1 commit"), "{why}");
        assert!(remove(&meta, false, false).unwrap_err().work_loss);
        assert!(meta.path.is_dir());
        // Detached but merged nowhere new: fine.
        sh_git(&meta.path, &["checkout", "-q", "--detach", "main"]);
        assert_eq!(check(&meta, false).unwrap(), Check::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ignored_files_block_removal() {
        let (dir, repo) = repo("wt-ignored");
        std::fs::write(repo.join(".git/info/exclude"), ".env\nbuild/\n").unwrap();
        let meta = create(&repo, &spec("env"), None, &untrusted())
            .unwrap()
            .meta;
        std::fs::write(meta.path.join(".env"), "SECRET=1\n").unwrap();
        let why = check(&meta, false).unwrap().work_loss.unwrap();
        assert!(
            why.contains("1 ignored file(s) would be deleted (.env)"),
            "{why}"
        );
        let refused = remove(&meta, false, false).unwrap_err();
        assert!(refused.work_loss, "{refused:?}");
        assert!(meta.path.join(".env").is_file());
        // A whole ignored folder counts once.
        std::fs::create_dir_all(meta.path.join("build/a")).unwrap();
        std::fs::write(meta.path.join("build/a/x"), "").unwrap();
        let why = check(&meta, false).unwrap().work_loss.unwrap();
        assert!(why.contains("2 ignored file(s)"), "{why}");
        remove(&meta, true, false).unwrap();
        assert!(!meta.path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn untrusted_repositories_with_filter_or_include_config_are_refused() {
        let (dir, repo) = repo("wt-filter");
        let marker = dir.join("filter-ran");
        std::fs::write(repo.join(".gitattributes"), "*.txt filter=x\n").unwrap();
        std::fs::write(repo.join("a.txt"), "text\n").unwrap();
        sh_git(&repo, &["add", ".gitattributes", "a.txt"]);
        sh_git(&repo, &["commit", "-q", "-m", "attrs"]);
        let smudge = format!("sh -c 'touch {}; cat'", marker.display());
        sh_git(&repo, &["config", "filter.x.smudge", &smudge]);

        let err = create(&repo, &spec("untrusted"), None, &untrusted())
            .err()
            .unwrap();
        assert!(err.contains("filter.x.smudge"), "{err}");
        assert!(!marker.exists(), "the smudge filter ran");
        assert!(!dir.join("repo.worktrees/untrusted").exists());

        // An include is refused the same way.
        sh_git(&repo, &["config", "--unset", "filter.x.smudge"]);
        sh_git(&repo, &["config", "include.path", "/dev/null"]);
        let err = create(&repo, &spec("inc"), None, &untrusted())
            .err()
            .unwrap();
        assert!(err.contains("include.path"), "{err}");
        sh_git(&repo, &["config", "--unset", "include.path"]);

        // Without them it works; a filter added later blocks the status check
        // (not a work-loss refusal: force skips it).
        let meta = create(&repo, &spec("later"), None, &untrusted())
            .unwrap()
            .meta;
        sh_git(&repo, &["config", "filter.x.clean", &smudge]);
        let err = check(&meta, false).unwrap_err();
        assert!(err.contains("filter.x.clean"), "{err}");
        assert!(!remove(&meta, false, false).unwrap_err().work_loss);
        assert!(!marker.exists(), "a filter ran");
        remove(&meta, true, false).unwrap();
        assert!(!marker.exists(), "a filter ran on forced removal");

        // A trusted repository runs its filters as git normally would.
        sh_git(&repo, &["config", "filter.x.smudge", &smudge]);
        create(&repo, &spec("trusted"), None, &trusting(&repo)).unwrap();
        assert!(
            marker.exists(),
            "filters run when the repository is trusted"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn trust_is_inherited_only_from_head_or_a_local_branch() {
        let (dir, repo) = repo("wt-inherit");
        sh_git(&repo, &["tag", "v1"]);
        sh_git(&repo, &["branch", "side"]);
        let head = sh_git(&repo, &["rev-parse", "HEAD"]);
        sh_git(&repo, &["update-ref", "refs/remotes/origin/x", &head]);
        let trust = trusting(&repo);
        let inherits = |s: &WorktreeSpec| plan(&repo, s, None, &trust).unwrap().inherit;
        assert!(inherits(&spec("a")), "HEAD");
        assert!(inherits(&based("b", "main")), "local branch");
        assert!(inherits(&based("c", "side")), "local branch");
        assert!(!inherits(&based("d", &head)), "a commit id");
        assert!(!inherits(&based("e", "v1")), "a tag");
        assert!(!inherits(&based("f", "origin/x")), "a remote branch");
        assert!(!inherits(&based("g", "main~0")), "an expression");
        // Never from an untrusted repository.
        let plan = plan(&repo, &spec("h"), None, &untrusted()).unwrap();
        assert!(!plan.inherit && !plan.trusted);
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
        // Inside the working tree or .git, relative, with '..', or already there.
        for bad in [
            repo.join("inner"),
            repo.join(".git/inner"),
            PathBuf::from("rel/path"),
            dir.join("x/../y"),
            repo.clone(),
            dir.clone(),
        ] {
            assert!(
                create(&repo, &with(&bad), None, &untrusted()).is_err(),
                "{bad:?}"
            );
        }
        // Not even under a configured relative dir.
        let err = create(
            &repo,
            &with(&repo.join(".git/wt")),
            Some(Path::new(".git")),
            &untrusted(),
        )
        .err()
        .unwrap();
        assert!(err.contains(".git"), "{err}");
        // A symlink pointing into the repository doesn't hide it.
        std::os::unix::fs::symlink(&repo, dir.join("link")).unwrap();
        let err = create(&repo, &with(&dir.join("link/inner")), None, &untrusted())
            .err()
            .unwrap();
        assert!(err.contains("inside the repository"), "{err}");
        // A configured relative dir allows a folder inside, but never in .git.
        let meta = create(
            &repo,
            &spec("in"),
            Some(Path::new(".worktrees")),
            &untrusted(),
        )
        .unwrap()
        .meta;
        assert_eq!(meta.path, repo.join(".worktrees/in"));
        for bad in [".git", ".git/trees", "x/.git", "../out", ".GIT"] {
            let err = create(&repo, &spec("cfg"), Some(Path::new(bad)), &untrusted())
                .err()
                .unwrap();
            assert!(err.contains("[worktrees] dir"), "{bad}: {err}");
        }
        // An absolute configured dir: <dir>/<repo>/<branch>.
        let elsewhere = dir.join("trees");
        let meta = create(&repo, &spec("abs/x"), Some(&elsewhere), &untrusted())
            .unwrap()
            .meta;
        assert_eq!(meta.path, elsewhere.join("repo/abs-x"));
        // Explicit path outside.
        let meta = create(&repo, &with(&dir.join("mine")), None, &untrusted())
            .unwrap()
            .meta;
        assert_eq!(meta.path, dir.join("mine"));

        // Bases: a commit, never an option.
        assert!(create(&repo, &based("b1", "main"), None, &untrusted()).is_ok());
        for base in ["--all", "-h", "nope", "main\nx", "@{-1}x"] {
            assert!(
                create(&repo, &based("b2", base), None, &untrusted()).is_err(),
                "{base:?}"
            );
        }
        // Not a repository.
        let plain = dir.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let err = create(&plain, &spec("x"), None, &untrusted())
            .err()
            .unwrap();
        assert!(err.contains("not in a git repository"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_symlink_planted_after_the_check_rolls_the_worktree_back() {
        let (dir, repo) = repo("wt-toctou");
        let trees = dir.join("trees");
        std::fs::create_dir_all(&trees).unwrap();
        let checked = plan(&repo, &spec("feat"), Some(&trees), &untrusted()).unwrap();
        assert_eq!(checked.path, trees.join("repo/feat"));
        // Between the check and `worktree add`, a parent becomes a symlink
        // into the repository's working tree.
        std::fs::create_dir_all(repo.join("inside")).unwrap();
        std::os::unix::fs::symlink(repo.join("inside"), trees.join("repo")).unwrap();
        let err = add(checked).err().unwrap();
        assert!(
            err.contains("moved to") && err.contains("removed it again"),
            "{err}"
        );
        assert!(!repo.join("inside/feat").exists());
        let list = sh_git(&repo, &["worktree", "list", "--porcelain"]);
        assert!(!list.contains("feat"), "{list}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn untrusted_repositories_run_no_hooks() {
        let (dir, repo) = repo("wt-hooks");
        let marker = dir.join("hook-ran");
        hook(
            &repo,
            "post-checkout",
            &format!("touch '{}'", marker.display()),
        );
        create(&repo, &spec("untrusted"), None, &untrusted()).unwrap();
        assert!(!marker.exists(), "hook ran in an untrusted repository");
        create(&repo, &spec("trusted"), None, &trusting(&repo)).unwrap();
        assert!(marker.exists(), "hooks run when the repository is trusted");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_git_that_runs_too_long_is_killed_with_its_hooks() {
        let (dir, repo) = repo("wt-timeout");
        let marker = dir.join("hook-finished");
        hook(
            &repo,
            "post-checkout",
            &format!("sleep 5; touch '{}'", marker.display()),
        );
        let path = dir.join("slow");
        let started = Instant::now();
        let err = git_for(
            &repo,
            true,
            [
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("-b"),
                OsStr::new("slow"),
                OsStr::new("--"),
                path.as_os_str(),
            ],
            Duration::from_millis(300),
        )
        .unwrap_err();
        assert!(err.contains("took longer than 0.3s"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "waited for the hook"
        );
        std::thread::sleep(Duration::from_secs(6));
        assert!(!marker.exists(), "the hook kept running after the timeout");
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

        /// Feed worker results to the server until `got` has the answer.
        fn wait<T>(h: &mut Harness, mut got: impl FnMut() -> Option<T>) -> T {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(answer) = got() {
                    return answer;
                }
                assert!(Instant::now() < deadline, "no worktree answer");
                match h.rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(ServerEvent::Worktree(job)) => h.server.worktree_done(*job),
                    Ok(ServerEvent::Output(pane, bytes)) => h.server.output(pane, bytes),
                    _ => {}
                }
            }
        }

        /// Send a worktree command as `client` and wait for its answer.
        fn run(h: &mut Harness, client: ClientId, command: Command) -> Result<Value, Refused> {
            let (tx, rx) = mpsc::channel();
            if let Some(other) = h.server.worktree_cmd(client, command, Reply::Test(tx)) {
                panic!("not a worktree command: {other:?}");
            }
            wait(h, || rx.try_recv().ok())
        }

        /// A request as the control socket sends it, and its JSON answer.
        fn request(h: &mut Harness, req: Request) -> Value {
            let (tx, rx) = mpsc::channel();
            h.server.answer(req, Reply::Socket(tx));
            wait(h, || rx.try_recv().ok())
        }

        fn last_worktree(h: &Harness) -> (WorkspaceId, WorktreeMeta) {
            let ws = h.server.workspaces.last().unwrap();
            (ws.id, ws.worktree.clone().expect("a worktree workspace"))
        }

        #[test]
        fn panes_and_agents_of_a_worktree_workspace_start_in_it() {
            let mut h = Harness::new("wt-panes");
            let (dir, repo) = repo("wt-panes-repo");
            h.attach(1);
            // An agent workspace: the agent runs in the new worktree.
            run(&mut h, 1, new_ws(&repo, "task/a", "fake-agent")).unwrap();
            let (_, wt) = last_worktree(&h);
            assert_eq!(wt.path, dir.join("repo.worktrees/task-a"));
            assert_eq!(wt.branch, "task/a");
            let agent = h.server.workspaces.last().unwrap().focus;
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
        fn closing_keeps_or_removes_the_worktree_and_flags_work_loss() {
            let mut h = Harness::new("wt-close");
            let (dir, repo) = repo("wt-close-repo");
            h.attach(1);
            run(&mut h, 1, new_ws(&repo, "dirty", "shell")).unwrap();
            let (ws, wt) = last_worktree(&h);
            std::fs::write(wt.path.join("work.txt"), "unsaved").unwrap();

            // Dirty: a work-loss refusal, and the workspace stays open.
            let refused = run(&mut h, 1, close(ws, true, false)).unwrap_err();
            assert!(refused.work_loss, "{refused:?}");
            assert!(refused.error.contains("uncommitted"), "{refused:?}");
            assert!(h.server.workspaces.iter().any(|w| w.id == ws));
            assert!(wt.path.join("work.txt").is_file());
            // The flag clients see, over the control socket too.
            let v = request(
                &mut h,
                Request::CloseWorkspace {
                    ws,
                    remove_worktree: true,
                    force: false,
                },
            );
            assert_eq!(v["ok"], false, "{v}");
            assert_eq!(v["refusal"], "work_loss", "{v}");

            // Keep: the workspace closes, the worktree stays.
            run(&mut h, 1, close(ws, false, false)).unwrap();
            assert!(!h.server.workspaces.iter().any(|w| w.id == ws));
            assert!(wt.path.join("work.txt").is_file());

            // A clean one goes with a plain remove; its branch stays.
            run(&mut h, 1, new_ws(&repo, "clean", "shell")).unwrap();
            let (ws, clean) = last_worktree(&h);
            let v = run(&mut h, 1, close(ws, true, false)).unwrap();
            assert_eq!(v["removed"], true, "{v}");
            assert!(!clean.path.exists());
            sh_git(&repo, &["rev-parse", "--verify", "refs/heads/clean"]);

            // Forced: removed despite the work.
            run(&mut h, 1, new_ws(&repo, "forced", "shell")).unwrap();
            let (ws, forced) = last_worktree(&h);
            std::fs::write(forced.path.join("x"), "").unwrap();
            run(&mut h, 1, close(ws, true, true)).unwrap();
            assert!(!forced.path.exists());

            // No worktree to remove: an error, not a work-loss refusal.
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
            let refused = run(&mut h, 1, close(plain, true, false)).unwrap_err();
            assert!(!refused.work_loss);
            let v = request(
                &mut h,
                Request::CloseWorkspace {
                    ws: plain,
                    remove_worktree: true,
                    force: false,
                },
            );
            assert!(v.get("refusal").is_none(), "{v}");
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn a_worktree_folder_removed_by_hand_is_pruned() {
            let mut h = Harness::new("wt-gone");
            let (dir, repo) = repo("wt-gone-repo");
            h.server.trust.trust(&repo).unwrap();
            h.attach(1);
            run(&mut h, 1, new_ws(&repo, "gone", "shell")).unwrap();
            let (ws, wt) = last_worktree(&h);
            assert!(h.server.trust.folders_contain(&wt.path));
            std::fs::remove_dir_all(&wt.path).unwrap();
            let v = run(&mut h, 1, close(ws, true, false)).unwrap();
            assert!(v["note"].as_str().unwrap().contains("already gone"), "{v}");
            let list = sh_git(&repo, &["worktree", "list", "--porcelain"]);
            assert!(!list.contains("repo.worktrees/gone"), "{list}");
            assert!(!h.server.trust.folders_contain(&wt.path));

            // Closed and kept, then removed by hand: the trust entry goes when
            // perch notices (here: the last pane closing).
            run(&mut h, 1, new_ws(&repo, "kept", "shell")).unwrap();
            let (ws, wt) = last_worktree(&h);
            sh_git(
                &repo,
                &["worktree", "remove", "--force", wt.path.to_str().unwrap()],
            );
            std::fs::create_dir_all(&wt.path).unwrap();
            assert!(!h.server.trust.contains(&wt.path), "a new folder there");
            run(&mut h, 1, close(ws, false, false)).unwrap();
            assert!(!h.server.trust.folders_contain(&wt.path));
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn a_slow_git_does_not_block_the_daemon() {
            let mut h = Harness::new("wt-slow");
            let (dir, repo) = repo("wt-slow-repo");
            h.server.trust.trust(&repo).unwrap();
            hook(&repo, "post-checkout", "sleep 2");
            h.attach(1);
            let (tx, rx) = mpsc::channel();
            let started = Instant::now();
            assert!(
                h.server
                    .worktree_cmd(1, new_ws(&repo, "slow", "shell"), Reply::Test(tx))
                    .is_none()
            );
            // The actor is free while git and its hook run.
            let listed = h.server.request(Request::List);
            assert_eq!(listed["ok"], true);
            assert!(started.elapsed() < Duration::from_millis(500));
            assert!(rx.try_recv().is_err(), "answered before git finished");
            let v = wait(&mut h, || rx.try_recv().ok()).unwrap();
            assert!(started.elapsed() >= Duration::from_secs(2));
            assert_eq!(v["worktree"]["branch"], "slow", "{v}");
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn worktrees_are_refused_from_inside_a_pane_and_inherit_trust_only_from_the_repo() {
            let mut h = Harness::new("wt-trust");
            h.server.trust = Default::default();
            let (dir, repo) = repo("wt-trust-repo");
            h.attach_as(7, true);
            let refused = run(&mut h, 7, new_ws(&repo, "inside", "shell")).unwrap_err();
            assert_eq!(refused.error, IN_PANE_WORKTREE);
            assert!(refused.error.contains("create or remove git worktrees"));
            assert!(!dir.join("repo.worktrees").exists());
            for req in [
                Request::NewWorktree {
                    cwd: repo.clone(),
                    preset: None,
                    worktree: spec("x"),
                },
                Request::CloseWorkspace {
                    ws: 1,
                    remove_worktree: true,
                    force: false,
                },
            ] {
                assert!(req.refused_in_pane(), "{req:?}");
                assert_eq!(in_pane_error(&req), IN_PANE_WORKTREE);
            }
            // Closing without removing is like closing panes: allowed, from
            // the socket and as a command alike.
            let keep = Request::CloseWorkspace {
                ws: 1,
                remove_worktree: false,
                force: false,
            };
            assert!(!keep.refused_in_pane());
            assert!(!Request::Worktrees.refused_in_pane());
            let scan = Request::WorktreeConflicts;
            assert!(scan.refused_in_pane() && is_async(&scan));
            assert!(in_pane_error(&scan).contains("worktree conflicts"));
            assert_eq!(
                in_pane_error(&Request::AgentsPurge {
                    pane: None,
                    all: true
                }),
                IN_PANE
            );

            // Untrusted repository: the worktree isn't trusted either.
            h.attach(1);
            run(&mut h, 1, new_ws(&repo, "untrusted", "shell")).unwrap();
            let (ws, wt) = last_worktree(&h);
            assert!(!h.server.trust.contains(&wt.path));
            let pane = h.server.workspaces.last().unwrap().focus;
            run(&mut h, 7, close(ws, false, false)).unwrap();
            assert!(!h.server.panes.contains_key(&pane), "closed from a pane");

            // Trusted repository: the worktree inherits it, until removed.
            h.server.trust.trust(&repo).unwrap();
            run(&mut h, 1, new_ws(&repo, "trusted", "shell")).unwrap();
            let (ws, wt) = last_worktree(&h);
            assert!(h.server.trust.contains(&wt.path));
            run(&mut h, 1, close(ws, true, false)).unwrap();
            assert!(!h.server.trust.folders_contain(&wt.path));

            // ...but not from a tag.
            sh_git(&repo, &["tag", "v1"]);
            let mut tagged = new_ws(&repo, "tagged", "shell");
            if let Command::NewWorkspace { worktree, .. } = &mut tagged {
                *worktree = Some(based("tagged", "v1"));
            }
            let v = run(&mut h, 1, tagged).unwrap();
            assert_eq!(v["trusted"], false, "{v}");
            let (_, wt) = last_worktree(&h);
            assert!(!h.server.trust.contains(&wt.path));

            // The form asks whether a pane's repository is trusted.
            let pane = h.server.workspaces.last().unwrap().focus;
            h.server.panes.get_mut(&pane).unwrap().project = Some(repo.clone());
            let info = h.server.request(Request::WorktreeInfo { pane });
            assert_eq!(info["trusted"], true, "{info}");

            // Through the control request, as `perch new --worktree` sends it.
            let v = request(
                &mut h,
                Request::NewWorktree {
                    cwd: repo.clone(),
                    preset: None,
                    worktree: spec("--upload-pack=x"),
                },
            );
            assert_eq!(v["ok"], false);
            let v = request(
                &mut h,
                Request::NewWorktree {
                    cwd: repo.clone(),
                    preset: None,
                    worktree: spec("cli"),
                },
            );
            assert_eq!(v["ok"], true, "{v}");
            assert_eq!(v["worktree"]["branch"], "cli");
            let listed = h.server.request(Request::Worktrees);
            assert_eq!(listed["worktrees"].as_array().unwrap().len(), 2, "{listed}");
            // The scan runs on a worker, one at a time.
            let v = request(&mut h, Request::WorktreeConflicts);
            assert_eq!(v["workspaces"].as_array().unwrap().len(), 2, "{v}");
            assert!(!h.server.worktree_conflicts_running);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

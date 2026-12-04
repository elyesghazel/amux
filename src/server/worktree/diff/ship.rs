//! Commit, push and open a pull request from the workspace (#83). Commits
//! run the repository's hooks and pushes use its remotes, so both need a
//! folder trusted in perch. A push never forces: replacing the remote
//! branch needs a lease naming the commit the client saw there.

use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{BUSY, Repo, Server, Slot, Step, Target};
use crate::server::worktree::{Refused, Reply, last_line, run_git_input};

/// A commit with its hooks; a push or a `gh` call over the network.
const COMMIT_TIME: Duration = Duration::from_secs(120);
const NET_TIME: Duration = Duration::from_secs(120);
const MAX_MESSAGE: usize = 64 * 1024;
const MAX_TITLE: usize = 256;
/// Hook or push output shown to the user: its end.
const MAX_SHOWN: usize = 16 * 1024;
/// Commit subjects read for the PR draft.
const MAX_SUBJECTS: usize = 50;
/// New files and remote-only commits listed by name.
const MAX_LISTED: usize = 20;

const UNTRUSTED: &str =
    "trust the folder in perch to commit or push: its hooks and remotes run as you";

/// Pushes, and `gh` calls, running now: a hung `gh` never blocks a push.
static PUSHES: AtomicUsize = AtomicUsize::new(0);
static GH_CALLS: AtomicUsize = AtomicUsize::new(0);
const MAX_NET: usize = 2;

struct NetSlot(&'static AtomicUsize);

impl NetSlot {
    fn take(running: &'static AtomicUsize) -> Option<Self> {
        if running.fetch_add(1, Ordering::SeqCst) >= MAX_NET {
            running.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(NetSlot(running))
    }
}

impl Drop for NetSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The end of a command's output, at most `MAX_SHOWN` bytes.
fn tail(text: &str) -> String {
    let text = text.trim_end();
    if text.len() <= MAX_SHOWN {
        return text.to_string();
    }
    let mut start = text.len() - MAX_SHOWN;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("…{}", &text[start..])
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

/// A git ref or remote name the client or the repository names: plain
/// characters, never an option.
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('-')
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./+".contains(&b))
}

fn full_sha(sha: &str) -> bool {
    (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Repo {
    /// stdout of `args` when git exits 0, else None.
    fn maybe(&self, args: &[&[u8]]) -> Option<String> {
        let out = self.raw(args, None).ok()?;
        (out.code == Some(0)).then(|| text(&out.stdout))
    }

    fn branch(&self) -> Result<String, String> {
        let b = self
            .maybe(&[b"symbolic-ref", b"--quiet", b"--short", b"HEAD"])
            .ok_or("HEAD is detached: check out a branch first")?;
        if !plain_name(&b) {
            return Err("the branch name has characters perch does not push".into());
        }
        Ok(b)
    }

    fn config(&self, key: &str) -> Option<String> {
        self.maybe(&[b"config", b"--get", key.as_bytes()])
            .filter(|r| !r.is_empty() && r != ".")
    }

    /// The remote the branch pushes to, as git picks it: its `pushRemote`,
    /// `remote.pushDefault`, its upstream's remote, else origin.
    fn remote(&self, branch: &str) -> Option<String> {
        let remote = self
            .config(&format!("branch.{branch}.pushRemote"))
            .or_else(|| self.config("remote.pushDefault"))
            .or_else(|| self.config(&format!("branch.{branch}.remote")))
            .or_else(|| {
                self.maybe(&[b"remote"])?
                    .lines()
                    .any(|r| r == "origin")
                    .then(|| "origin".to_string())
            })?;
        plain_name(&remote).then_some(remote)
    }

    /// The branch a PR goes into: the remote's default, else main/master.
    fn base(&self, remote: Option<&str>) -> Option<String> {
        let remote = remote?;
        let head = format!("refs/remotes/{remote}/HEAD");
        let prefix = format!("{remote}/");
        if let Some(b) = self.maybe(&[b"symbolic-ref", b"--quiet", b"--short", head.as_bytes()])
            && let Some(b) = b.strip_prefix(&prefix)
            && plain_name(b)
        {
            return Some(b.to_string());
        }
        ["main", "master"].into_iter().map(String::from).find(|b| {
            let r = format!("refs/remotes/{remote}/{b}");
            self.maybe(&[b"rev-parse", b"--verify", b"--quiet", r.as_bytes()])
                .is_some()
        })
    }
}

/// A commit subject for the staged files, until a text model writes one
/// (#88).
fn draft_message(staged: &[String]) -> String {
    match staged {
        [] => String::new(),
        [one] => format!("Update {one}"),
        many => {
            let dirs: Vec<&str> = many
                .iter()
                .map(|p| p.rsplit_once('/').map_or("", |(d, _)| d))
                .collect();
            if !dirs[0].is_empty() && dirs.iter().all(|d| *d == dirs[0]) {
                format!("Update {} files in {}", many.len(), dirs[0])
            } else {
                format!("Update {} files", many.len())
            }
        }
    }
}

/// A PR title and body from the branch's commits.
fn draft_pr(branch: &str, subjects: &[String]) -> (String, String) {
    let title = match subjects {
        [one] => one.clone(),
        _ => {
            let name = branch.rsplit('/').next().unwrap_or(branch);
            let words = name.replace(['-', '_'], " ");
            let mut c = words.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
                None => branch.to_string(),
            }
        }
    };
    let body = subjects
        .iter()
        .rev()
        .map(|s| format!("- {s}"))
        .collect::<Vec<_>>()
        .join("\n");
    (title, body)
}

/// Branch, upstream, staged files and drafts for the commit bar.
fn git_state(target: Target) -> Result<Value, String> {
    let repo = Repo::open(target)?;
    let status = repo.status()?;
    let changed = status.len();
    let paths = |all: bool| -> Vec<String> {
        status
            .iter()
            .filter(|(x, _, _)| all || !matches!(x, b' ' | b'?' | b'!'))
            .map(|(_, _, p)| String::from_utf8_lossy(p).into_owned())
            .collect()
    };
    let staged = paths(false);
    let untracked: Vec<String> = status
        .iter()
        .filter(|(x, _, _)| *x == b'?')
        .take(MAX_LISTED)
        .map(|(_, _, p)| String::from_utf8_lossy(p).into_owned())
        .collect();
    let untracked_count = status.iter().filter(|(x, _, _)| *x == b'?').count();
    // Nothing staged: the draft names every change ("stage all").
    let draft = draft_message(&if staged.is_empty() {
        paths(true)
    } else {
        staged.clone()
    });
    let branch = repo.branch().ok();
    let remote = branch.as_deref().and_then(|b| repo.remote(b));
    let base = repo.base(remote.as_deref());
    let upstream_sha = match (&remote, &branch) {
        (Some(r), Some(b)) => {
            let r = format!("refs/remotes/{r}/{b}");
            repo.maybe(&[b"rev-parse", b"--verify", b"--quiet", r.as_bytes()])
        }
        _ => None,
    };
    let (ahead, behind) = match &upstream_sha {
        Some(sha) => {
            let range = format!("{sha}...HEAD");
            repo.maybe(&[b"rev-list", b"--left-right", b"--count", range.as_bytes()])
                .and_then(|c| {
                    let mut n = c.split_whitespace().map(|n| n.parse::<u64>().ok());
                    Some((n.next()??, n.next()??))
                })
                .map_or((None, None), |(behind, ahead)| (Some(ahead), Some(behind)))
        }
        None => (None, None),
    };
    // What a lease push would drop from the remote branch, as of the last
    // fetch: shown before the user confirms it.
    let behind_commits: Vec<String> = match &upstream_sha {
        Some(sha) if behind.is_some_and(|b| b > 0) => {
            let range = format!("HEAD..{sha}");
            let max = format!("--max-count={MAX_LISTED}");
            repo.maybe(&[
                b"log",
                b"--no-show-signature",
                max.as_bytes(),
                b"--format=%h %an: %s",
                range.as_bytes(),
                b"--",
            ])
            .map(|s| s.lines().map(String::from).collect())
            .unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let subjects: Vec<String> = match (&remote, &base) {
        (Some(r), Some(b)) if branch.as_deref() != Some(b) => {
            let range = format!("refs/remotes/{r}/{b}..HEAD");
            let max = format!("--max-count={MAX_SUBJECTS}");
            repo.maybe(&[
                b"log",
                b"--no-show-signature",
                max.as_bytes(),
                b"--format=%s",
                range.as_bytes(),
                b"--",
            ])
            .map(|s| s.lines().map(String::from).collect())
            .unwrap_or_default()
        }
        _ => Vec::new(),
    };
    let (pr_title, pr_body) = draft_pr(branch.as_deref().unwrap_or(""), &subjects);
    Ok(json!({
        "ok": true,
        "trusted": repo.target.trusted,
        "branch": branch,
        "remote": remote,
        "base": base,
        "upstream_sha": upstream_sha,
        "ahead": ahead,
        "behind": behind,
        "behind_commits": behind_commits,
        "untracked": untracked,
        "untracked_count": untracked_count,
        "staged": staged,
        "changed": changed,
        "draft_message": draft,
        "pr_title": pr_title,
        "pr_body": pr_body,
    }))
}

/// Commit the staged files (all changes with `all`) with the repository's
/// hooks. A failing hook is an answer `{ok:false, error, output}`.
fn commit(target: Target, message: String, all: bool) -> Result<Value, String> {
    if !target.trusted {
        return Err(UNTRUSTED.into());
    }
    if message.trim().is_empty() {
        return Err("write a commit message".into());
    }
    if message.len() > MAX_MESSAGE || message.contains('\0') {
        return Err("the commit message is too long or has a NUL".into());
    }
    let mut repo = Repo::open(target)?;
    repo.deadline = Instant::now() + COMMIT_TIME;
    if all {
        repo.out(&[b"add", b"--all"], &[0])?;
    }
    let staged = repo
        .status()?
        .iter()
        .any(|(x, _, _)| !matches!(x, b' ' | b'?' | b'!'));
    if !staged {
        return Err("nothing is staged to commit".into());
    }
    let out = repo.raw(
        &[b"commit", b"--quiet", b"--cleanup=strip", b"--file=-"],
        Some(message.into_bytes()),
    )?;
    if out.code != Some(0) {
        let shown = tail(&format!("{}\n{}", text(&out.stdout), out.stderr.trim()));
        return Ok(json!({
            "ok": false,
            "error": "the commit failed: a hook or git refused it",
            "output": shown.trim(),
        }));
    }
    let hash = repo
        .maybe(&[b"rev-parse", b"HEAD"])
        .ok_or("committed, but HEAD cannot be read")?;
    let subject = repo
        .maybe(&[b"log", b"-1", b"--no-show-signature", b"--format=%s"])
        .unwrap_or_default();
    Ok(json!({ "ok": true, "hash": hash, "subject": subject }))
}

/// Push the branch to its remote. Never forced: with `lease`, the remote
/// branch is replaced only while it still points at that commit.
fn push(target: Target, lease: Option<String>, dropping: Option<u64>) -> Result<Value, String> {
    if !target.trusted {
        return Err(UNTRUSTED.into());
    }
    if lease.as_deref().is_some_and(|l| !full_sha(l)) {
        return Err("a lease names the full commit hash the remote branch had".into());
    }
    let mut repo = Repo::open(target)?;
    let branch = repo.branch()?;
    let remote = repo
        .remote(&branch)
        .ok_or("the repository has no remote to push to")?;
    if let Some(sha) = &lease {
        // The user confirmed dropping exactly the commits they were shown;
        // a fetch since then that brought more is refused.
        let range = format!("HEAD..{sha}");
        let n = repo
            .maybe(&[b"rev-list", b"--count", range.as_bytes(), b"--"])
            .and_then(|n| n.parse::<u64>().ok())
            .ok_or("the leased commit is not in this repository: refresh")?;
        if dropping != Some(n) {
            return Err(
                "the remote branch has commits you were not shown: refresh and check them".into(),
            );
        }
    }
    let tracking = format!("branch.{branch}.merge");
    let upstream = repo.maybe(&[b"config", b"--get", tracking.as_bytes()]);
    if repo.config("core.sshCommand").is_none() && std::env::var_os("GIT_SSH_COMMAND").is_none() {
        repo.env
            .push(("GIT_SSH_COMMAND", "ssh -o BatchMode=yes".to_string()));
    }
    repo.net = true;
    repo.deadline = Instant::now() + NET_TIME;
    let refspec = format!("HEAD:refs/heads/{branch}");
    let mut args: Vec<Vec<u8>> = vec![b"push".to_vec(), b"--porcelain".to_vec()];
    if upstream.is_none() {
        args.push(b"--set-upstream".to_vec());
    }
    if let Some(sha) = &lease {
        args.push(format!("--force-with-lease=refs/heads/{branch}:{sha}").into_bytes());
    }
    args.extend([
        b"--".to_vec(),
        remote.clone().into_bytes(),
        refspec.into_bytes(),
    ]);
    let args: Vec<&[u8]> = args.iter().map(Vec::as_slice).collect();
    let out = repo.raw(&args, None)?;
    let shown = tail(&format!("{}\n{}", text(&out.stdout), out.stderr.trim()));
    if out.code == Some(0) {
        return Ok(
            json!({ "ok": true, "remote": remote, "branch": branch, "output": shown.trim() }),
        );
    }
    // `--porcelain`: a line `!<tab>from:to<tab>[rejected] (reason)`.
    let stdout = text(&out.stdout);
    let rejected = stdout.lines().any(|l| l.starts_with('!'));
    let stale = stdout.contains("stale info");
    let error = if stale {
        "the remote branch moved since you looked: refresh and check before replacing it"
    } else if rejected {
        "the remote branch has commits this one lacks: pull them, or replace it with a lease"
    } else {
        "the push failed"
    };
    Ok(json!({
        "ok": false,
        "error": error,
        "rejected": rejected && !stale,
        "output": shown.trim(),
    }))
}

/// `gh` in the workspace folder, without a prompt or update check. The git
/// it runs is pinned like perch's own (#41): the worktree's admin entry,
/// never what a `.git` file there points at, and no fsmonitor.
fn gh(
    program: &OsStr,
    repo: &Repo,
    args: &[&str],
    input: Option<Vec<u8>>,
) -> Result<super::super::GitOut, String> {
    let dir = &repo.target.dir;
    let mut cmd = Command::new(program);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(key);
        }
    }
    match (&repo.target.repo, &repo.admin) {
        (Some(main), Some(admin)) => {
            cmd.env("GIT_DIR", admin)
                .env("GIT_COMMON_DIR", main.join(".git"));
        }
        _ => {
            cmd.env("GIT_DIR", dir.join(".git"));
        }
    }
    cmd.current_dir(dir)
        .env("GIT_WORK_TREE", dir)
        .env(
            "GIT_CONFIG_PARAMETERS",
            "'core.fsmonitor=false' 'protocol.ext.allow=never'",
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .env("SSH_ASKPASS_REQUIRE", "never")
        .env("GCM_INTERACTIVE", "never")
        .env("NO_COLOR", "1");
    run_git_input(cmd, args, NET_TIME, input).map_err(|e| e.replacen("git", "gh", 1))
}

/// The branch's pull request and a summary of its checks; `pr: null` when
/// there is none.
fn pr_status(target: Target, program: &OsStr) -> Result<Value, String> {
    if !target.trusted {
        return Err(UNTRUSTED.into());
    }
    let repo = Repo::open(target)?;
    let branch = repo.branch()?;
    // `--head`: by branch name only, never read as a PR number.
    let out = gh(
        program,
        &repo,
        &[
            "pr",
            "list",
            "--head",
            &branch,
            "--state",
            "all",
            "--limit",
            "1",
            "--json",
            "number,url,state,isDraft,statusCheckRollup",
        ],
        None,
    )?;
    if out.code != Some(0) {
        return Err(format!("gh pr list failed: {}", last_line(&out.stderr)));
    }
    let list: Value = serde_json::from_slice(&out.stdout).map_err(|_| "gh returned no JSON")?;
    let Some(v) = list.as_array().and_then(|a| a.first()) else {
        return Ok(json!({ "ok": true, "pr": null }));
    };
    let url = v["url"].as_str().unwrap_or_default();
    if !url.starts_with("https://") {
        return Err("gh returned a PR without an https link".into());
    }
    let (mut passed, mut failed, mut pending) = (0, 0, 0);
    for c in v["statusCheckRollup"].as_array().into_iter().flatten() {
        let state = c["conclusion"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or(c["state"].as_str())
            .unwrap_or("");
        match state.to_ascii_uppercase().as_str() {
            "SUCCESS" | "NEUTRAL" | "SKIPPED" => passed += 1,
            "FAILURE" | "ERROR" | "CANCELLED" | "TIMED_OUT" | "ACTION_REQUIRED"
            | "STARTUP_FAILURE" => failed += 1,
            _ => pending += 1,
        }
    }
    let checks = if failed > 0 {
        "fail"
    } else if pending > 0 {
        "pending"
    } else if passed > 0 {
        "pass"
    } else {
        "none"
    };
    Ok(json!({
        "ok": true,
        "pr": {
            "number": v["number"],
            "url": url,
            "state": v["state"],
            "draft": v["isDraft"],
            "checks": checks,
            "passed": passed,
            "failed": failed,
            "pending": pending,
        },
    }))
}

/// Open a pull request for the pushed branch with `gh pr create`.
fn pr_create(
    target: Target,
    program: &OsStr,
    title: String,
    body: String,
    base: Option<String>,
    draft: bool,
) -> Result<Value, String> {
    if !target.trusted {
        return Err(UNTRUSTED.into());
    }
    let title = title.trim().to_string();
    if title.is_empty() || title.len() > MAX_TITLE || title.contains(['\n', '\r', '\0']) {
        return Err("the PR title must be one line of at most 256 bytes".into());
    }
    if body.len() > MAX_MESSAGE || body.contains('\0') {
        return Err("the PR description is too long".into());
    }
    let repo = Repo::open(target)?;
    let branch = repo.branch()?;
    let base = match base.filter(|b| !b.is_empty()) {
        Some(b) => b,
        None => repo
            .base(repo.remote(&branch).as_deref())
            .ok_or("name the branch the PR goes into")?,
    };
    if !plain_name(&base) || base == branch {
        return Err("invalid base branch".into());
    }
    let mut args = vec![
        "pr",
        "create",
        "--head",
        &branch,
        "--base",
        &base,
        "--title",
        &title,
        "--body-file",
        "-",
    ];
    if draft {
        args.push("--draft");
    }
    let out = gh(program, &repo, &args, Some(body.into_bytes()))?;
    if out.code != Some(0) {
        return Ok(json!({
            "ok": false,
            "error": "gh pr create failed",
            "output": tail(&format!("{}\n{}", text(&out.stdout), out.stderr.trim())).trim(),
        }));
    }
    let url = text(&out.stdout)
        .lines()
        .rev()
        .find(|l| l.starts_with("https://"))
        .map(String::from)
        .ok_or("gh created no PR link")?;
    Ok(json!({ "ok": true, "url": url }))
}

impl Server {
    fn ship_job(
        &mut self,
        ws: crate::proto::WorkspaceId,
        net: Option<&'static AtomicUsize>,
        reply: Reply,
        work: impl FnOnce(Target) -> Result<Value, String> + Send + 'static,
    ) {
        let target = match self.diff_target(ws) {
            Ok(t) => t,
            Err(e) => return self.deliver(reply, Err(Refused::other(e))),
        };
        if let Some(running) = net {
            match NetSlot::take(running) {
                Some(slot) => self.worktree_job(reply, move || {
                    let done = work(target);
                    drop(slot);
                    Step::Diff(done)
                }),
                None => self.deliver(
                    reply,
                    Err(Refused::other(
                        "another push or GitHub call is running: try again in a moment",
                    )),
                ),
            }
        } else {
            match Slot::take() {
                Some(slot) => self.worktree_job(reply, move || {
                    let done = work(target);
                    drop(slot);
                    Step::Diff(done)
                }),
                None => self.deliver(reply, Err(Refused::other(BUSY))),
            }
        }
    }

    pub(in crate::server) fn start_workspace_git(
        &mut self,
        ws: crate::proto::WorkspaceId,
        reply: Reply,
    ) {
        self.ship_job(ws, None, reply, git_state);
    }

    pub(in crate::server) fn start_workspace_commit(
        &mut self,
        ws: crate::proto::WorkspaceId,
        message: String,
        all: bool,
        reply: Reply,
    ) {
        if message.len() > MAX_MESSAGE {
            return self.deliver(reply, Err(Refused::other("commit message too long")));
        }
        self.ship_job(ws, None, reply, move |t| commit(t, message, all));
    }

    pub(in crate::server) fn start_workspace_push(
        &mut self,
        ws: crate::proto::WorkspaceId,
        lease: Option<String>,
        dropping: Option<u64>,
        reply: Reply,
    ) {
        self.ship_job(ws, Some(&PUSHES), reply, move |t| push(t, lease, dropping));
    }

    pub(in crate::server) fn start_workspace_pr(
        &mut self,
        ws: crate::proto::WorkspaceId,
        reply: Reply,
    ) {
        self.ship_job(ws, Some(&GH_CALLS), reply, |t| {
            pr_status(t, OsStr::new("gh"))
        });
    }

    pub(in crate::server) fn start_workspace_pr_create(
        &mut self,
        ws: crate::proto::WorkspaceId,
        title: String,
        body: String,
        base: Option<String>,
        draft: bool,
        reply: Reply,
    ) {
        if title.len() > MAX_TITLE || body.len() > MAX_MESSAGE {
            return self.deliver(reply, Err(Refused::other("PR text too long")));
        }
        self.ship_job(ws, Some(&GH_CALLS), reply, move |t| {
            pr_create(t, OsStr::new("gh"), title, body, base, draft)
        });
    }
}

#[cfg(test)]
mod tests;

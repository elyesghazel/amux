//! The `gh` calls and the git steps of a watcher (#30). Everything here
//! blocks and runs on a worker thread.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::super::agent::clip;
use super::super::worktree::{git, git_for};

const GH_TIMEOUT: Duration = Duration::from_secs(30);
const PUSH_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_OUTPUT: u64 = 4 << 20;

/// Run `gh` in its own process group with `input` on stdin; kill the group
/// after the time limit. It never runs inside a repository, so no repository
/// config applies to it.
fn gh(program: &str, args: &[String], input: Option<&str>) -> Result<String, String> {
    let mut command = Command::new(program);
    for (key, _) in std::env::vars_os() {
        let key_text = key.to_string_lossy();
        if key_text.starts_with("GIT_") || key_text == "GH_REPO" {
            command.env_remove(&key);
        }
    }
    let mut child = command
        .args(args)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .current_dir("/")
        .stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot run {program}: {e}"))?;
    let group = child.id() as libc::pid_t;
    let kill = || {
        // SAFETY: signals the process group the child leads.
        unsafe { libc::kill(-group, libc::SIGKILL) };
    };
    if let (Some(mut stdin), Some(input)) = (child.stdin.take(), input) {
        let input = input.to_owned();
        std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
    }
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
                let _ = (&mut stream).take(MAX_OUTPUT).read_to_end(&mut buf);
                let _ = std::io::copy(&mut stream, &mut std::io::sink());
            }
            let _ = tx.send((i, buf));
        });
    }
    drop(tx);
    let deadline = Instant::now() + GH_TIMEOUT;
    let mut out = [Vec::new(), Vec::new()];
    for _ in 0..2 {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok((i, buf)) => out[i] = buf,
            Err(_) => {
                kill();
                let _ = child.wait();
                return Err("gh took too long and was stopped".into());
            }
        }
    }
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                kill();
                let _ = child.wait();
                return Err("gh took too long and was stopped".into());
            }
        }
    };
    let [stdout, stderr] = out;
    if status.success() {
        return Ok(String::from_utf8_lossy(&stdout).into_owned());
    }
    let error = String::from_utf8_lossy(&stderr);
    let line = error.lines().rev().find(|l| !l.trim().is_empty());
    Err(format!(
        "gh failed: {}",
        clip(
            &super::super::agent::visible(line.unwrap_or("no message")),
            300
        )
    ))
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

/// `GET path` with `key=value` fields.
pub fn gh_get(program: &str, path: &str, fields: &[String]) -> Result<Value, String> {
    let mut args = strings(&["api", "--method", "GET", path, "--hostname", "github.com"]);
    for field in fields {
        // `-f` takes the value literally (`-F` would read `@file`).
        args.push("-f".into());
        args.push(field.clone());
    }
    let out = gh(program, &args, None)?;
    serde_json::from_str(&out).map_err(|e| format!("gh returned no JSON: {e}"))
}

/// A mention in agent text must not notify anyone.
pub fn defuse(text: &str) -> String {
    text.replace('@', "@\u{200b}")
}

/// Post `body` as a comment on issue or pull request `number`.
pub fn comment(
    program: &str,
    repo: &str,
    number: u64,
    body: &str,
) -> Result<Option<String>, String> {
    let mut args = strings(&["issue", "comment"]);
    args.push(number.to_string());
    let target = format!("github.com/{repo}");
    args.extend(strings(&["--repo", &target, "--body-file", "-"]));
    let out = gh(program, &args, Some(&defuse(body)))?;
    Ok(link(&out))
}

fn link(out: &str) -> Option<String> {
    out.split_whitespace()
        .rev()
        .find(|w| w.starts_with("https://"))
        .map(|w| clip(w, 500))
}

/// Inspect the branch in the repository's object database. Reading the
/// worktree would run configured clean filters on agent-written files.
pub fn inspect(repo: &Path, branch: &str, base: &str) -> Result<String, String> {
    let reference = format!("refs/heads/{branch}^{{commit}}");
    let head = git(
        repo,
        false,
        ["--no-replace-objects", "rev-parse", "--verify", &reference],
    )?;
    if head == base {
        return Err("the agent committed nothing".into());
    }
    git(
        repo,
        false,
        [
            "--no-replace-objects",
            "merge-base",
            "--is-ancestor",
            base,
            &head,
        ],
    )
    .map_err(|_| "the proposed commit does not descend from the worktree base".to_string())?;
    Ok(head)
}

/// Whether the remote `url` is the GitHub repository `repo`.
pub fn remote_is(url: &str, repo: &str) -> bool {
    let path = url
        .strip_prefix("https://github.com/")
        .or_else(|| url.strip_prefix("git@github.com:"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"));
    path.is_some_and(|path| {
        let path = path.trim_end_matches('/');
        path.strip_suffix(".git")
            .unwrap_or(path)
            .eq_ignore_ascii_case(repo)
    })
}

pub struct PullRequest {
    pub gh: String,
    pub repo: String,
    /// The main repository of the worktree.
    pub root: PathBuf,
    pub branch: String,
    /// The commit that was shown for review: exactly this one is pushed.
    pub commit: String,
    pub title: String,
    pub body: String,
}

/// Push the reviewed commit as `branch` and open the pull request. Hooks
/// never run: the agent that wrote the commits could have planted them.
pub fn pull_request(pr: &PullRequest) -> Result<Option<String>, String> {
    let url = git(&pr.root, false, ["remote", "get-url", "--push", "origin"])
        .map_err(|e| format!("the repository has no origin to push to: {e}"))?;
    if url.contains('\n') || url.starts_with('-') || !remote_is(&url, &pr.repo) {
        return Err(format!(
            "origin doesn't point at {}; nothing pushed",
            pr.repo
        ));
    }
    let resolved = git(&pr.root, false, ["ls-remote", "--get-url", "--", &url])?;
    if resolved != url {
        return Err("Git rewrites the verified push URL: nothing pushed".into());
    }
    let refspec = format!("{}:refs/heads/{}", pr.commit, pr.branch);
    git_for(
        &pr.root,
        false,
        ["push", "--no-verify", "--", &url, &refspec],
        PUSH_TIMEOUT,
    )
    .map_err(|e| format!("push failed: {e}"))?;
    let target = format!("github.com/{}", pr.repo);
    let mut args = strings(&["pr", "create", "--repo", &target, "--head", &pr.branch]);
    args.push(format!("--title={}", defuse(&pr.title)));
    args.extend(strings(&["--body-file", "-"]));
    let out = gh(&pr.gh, &args, Some(&defuse(&pr.body)))
        .map_err(|e| format!("pushed {}, but {e}", pr.branch))?;
    Ok(link(&out))
}

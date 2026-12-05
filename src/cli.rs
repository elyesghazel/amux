//! `perch spawn / ls / read / send / wait / close`: drive the perch you run in
//! from a shell or script. The MCP tools use the same functions.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::ipc::{self, Request, SpawnReq};
use crate::proto::WorktreeSpec;

pub fn list() -> Result<Vec<Value>> {
    let v = ipc::request(&Request::List)?;
    Ok(v.get("panes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

fn state(p: &Value) -> &str {
    p.get("state").and_then(Value::as_str).unwrap_or("gone")
}

fn settled(s: &str) -> bool {
    matches!(s, "done" | "needs_input" | "exited" | "gone")
}

/// Agents this pane spawned. Outside a pane: every spawned agent.
pub fn my_agents(panes: &[Value]) -> Vec<u32> {
    let me = ipc::own_pane();
    panes
        .iter()
        .filter(|p| match me {
            Some(me) => p.get("parent").and_then(Value::as_u64) == Some(u64::from(me)),
            None => !p.get("parent").is_none_or(Value::is_null),
        })
        .filter_map(|p| p.get("id").and_then(Value::as_u64).map(|i| i as u32))
        .collect()
}

/// Block until the agents are settled (done, needs input, exited) - all of
/// them, or any one with `any`. Returns their final status, with replies.
pub fn wait(ids: Option<Vec<u32>>, any: bool, timeout: Duration) -> Result<(bool, Vec<Value>)> {
    let start = Instant::now();
    let ids = match ids {
        Some(ids) if !ids.is_empty() => ids,
        _ => my_agents(&list()?),
    };
    if ids.is_empty() {
        bail!("no agents to wait for");
    }
    // Last seen status per id, so an agent whose pane closed keeps its name.
    let mut seen: std::collections::HashMap<u32, Value> = Default::default();
    loop {
        let panes = list()?;
        let status: Vec<Value> = ids
            .iter()
            .map(|id| {
                match panes
                    .iter()
                    .find(|p| p.get("id").and_then(Value::as_u64) == Some(u64::from(*id)))
                {
                    Some(p) => {
                        seen.insert(*id, p.clone());
                        p.clone()
                    }
                    None => {
                        let mut p = seen.get(id).cloned().unwrap_or_else(|| json!({ "id": id }));
                        p["state"] = json!("gone");
                        p
                    }
                }
            })
            .collect();
        let n_settled = status.iter().filter(|p| settled(state(p))).count();
        let finished = if any {
            n_settled > 0
        } else {
            n_settled == status.len()
        };
        if finished || start.elapsed() >= timeout {
            let with_replies = status.into_iter().map(with_reply).collect();
            return Ok((finished, with_replies));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Attach the agent's last reply (or its screen if it has none) to a status.
fn with_reply(mut p: Value) -> Value {
    let Some(id) = p.get("id").and_then(Value::as_u64) else {
        return p;
    };
    if !settled(state(&p)) || state(&p) == "gone" {
        return p;
    }
    if let Ok(r) = ipc::request(&Request::Read {
        from: ipc::own_pane(),
        token: ipc::own_token(),
        pane: id as u32,
        lines: Some(25),
    }) {
        match r.get("reply").filter(|v| !v.is_null()) {
            Some(reply) => p["reply"] = reply.clone(),
            None => p["screen"] = r.get("screen").cloned().unwrap_or(Value::Null),
        }
    }
    p
}

fn pane_id(s: Option<&String>) -> Result<u32> {
    s.context("missing pane id")?
        .trim_start_matches('%')
        .parse()
        .context("pane id must be a number")
}

/// `perch mention THREAD @PROFILE MESSAGE`.
pub fn mention(args: &[String]) -> Result<()> {
    const USAGE: &str = "usage: perch mention THREAD @PROFILE MESSAGE";
    let thread = pane_id(args.first())?;
    let handle = args
        .get(1)
        .and_then(|arg| arg.strip_prefix('@'))
        .context(USAGE)?;
    if args.len() < 3 {
        bail!("{USAGE}");
    }
    let reply = ipc::request(&Request::ProfileMention {
        thread,
        handle: handle.into(),
        text: args[2..].join(" "),
    })?;
    let pane = reply["pane"]["id"]
        .as_u64()
        .context("missing profile pane ID")?;
    println!("@{handle} in pane {pane}");
    Ok(())
}

/// `perch agents purge ID|--all`.
pub fn agents(args: &[String]) -> Result<()> {
    let req = match args {
        [purge, all] if purge == "purge" && all == "--all" => Request::AgentsPurge {
            pane: None,
            all: true,
        },
        [purge, pane] if purge == "purge" => Request::AgentsPurge {
            pane: Some(pane_id(Some(pane))?),
            all: false,
        },
        _ => bail!("usage: perch agents purge ID|--all"),
    };
    let v = ipc::request(&req)?;
    let deleted = v.get("deleted_events").and_then(Value::as_u64).unwrap_or(0);
    let panes = v.get("panes").and_then(Value::as_array).map_or(0, Vec::len);
    println!("purged {deleted} stored events; cleared {panes} agent pane(s)");
    Ok(())
}

/// `perch new --worktree BRANCH [--base REF] [--path DIR] [--cwd DIR] [-p PRESET]`.
pub fn new_workspace(args: &[String]) -> Result<()> {
    const USAGE: &str =
        "usage: perch new --worktree BRANCH [--base REF] [--path DIR] [--cwd DIR] [-p PRESET]";
    let mut worktree = WorktreeSpec::default();
    let (mut cwd, mut preset) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().cloned().context(USAGE);
        match a.as_str() {
            "--worktree" | "-b" => worktree.branch = value()?,
            "--base" => worktree.base = Some(value()?),
            "--path" => worktree.path = Some(absolute(value()?)?),
            "--cwd" => cwd = Some(absolute(value()?)?),
            "--preset" | "-p" => preset = Some(value()?),
            _ => bail!("{USAGE}"),
        }
    }
    if worktree.branch.is_empty() {
        bail!("{USAGE}");
    }
    let cwd = match cwd {
        Some(cwd) => cwd,
        None => std::env::current_dir()?,
    };
    let v = ipc::request(&Request::NewWorktree {
        cwd,
        preset,
        worktree,
    })?;
    println!(
        "workspace {} pane {} branch {} in {}",
        v["workspace"],
        v["pane"],
        v["worktree"]["branch"].as_str().unwrap_or("-"),
        v["worktree"]["path"].as_str().unwrap_or("-")
    );
    Ok(())
}

/// Every worktree was compared and none shares a path.
fn all_clear(v: &Value) -> bool {
    v["workspaces"].as_array().is_some_and(|all| {
        all.iter()
            .all(|w| w["shared_paths"] == 0 && !w["error"].is_string())
    })
}

/// The flagged workspaces, then those that could not be compared. An
/// unchecked worktree never reads as "no overlap".
fn conflict_report(v: &Value) -> String {
    let all: Vec<&Value> = v["workspaces"].as_array().into_iter().flatten().collect();
    let flagged: Vec<_> = all
        .iter()
        .filter(|w| w["shared_paths"].as_u64() > Some(0))
        .collect();
    let unchecked: Vec<_> = all.iter().filter(|w| w["error"].is_string()).collect();
    let mut out = String::new();
    if flagged.is_empty() {
        let checked = all.len() - unchecked.len();
        out += &format!("no shared changed paths in {checked} checked worktree(s)\n");
    } else {
        out += "potential conflicts: these worktrees changed the same paths\n";
        out += &format!("{:<4} {:<24} {:<6} PATHS\n", "WS", "BRANCH", "SHARED");
    }
    for w in flagged {
        let examples: Vec<&str> = w["examples"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let total = w["shared_paths"].as_u64().unwrap_or(0);
        let more = total.saturating_sub(examples.len() as u64);
        out += &format!(
            "{:<4} {:<24} {total:<6} {}",
            w["workspace"].as_u64().unwrap_or(0),
            w["branch"].as_str().unwrap_or("-"),
            examples.join(", ")
        );
        if more > 0 {
            out += &format!(" (+{more} more)");
        }
        out += "\n";
    }
    for w in unchecked {
        out += &format!(
            "not checked: workspace {} ({}): {}\n",
            w["workspace"].as_u64().unwrap_or(0),
            w["branch"].as_str().unwrap_or("-"),
            w["error"].as_str().unwrap_or("-")
        );
    }
    out
}

/// `perch worktree ls|conflicts` and `perch worktree close WS [--remove] [--force]`.
pub fn worktree(args: &[String]) -> Result<()> {
    const USAGE: &str = "usage: perch worktree ls | conflicts | close WS [--remove [--force]]";
    match args.first().map(String::as_str) {
        Some("ls") | Some("list") | None => {
            let v = ipc::request(&Request::Worktrees)?;
            println!("{:<4} {:<24} {:<10} PATH", "WS", "BRANCH", "BASE");
            for w in v["worktrees"].as_array().into_iter().flatten() {
                let wt = &w["worktree"];
                let base = wt["base"].as_str().unwrap_or("-");
                println!(
                    "{:<4} {:<24} {:<10} {}",
                    w["workspace"].as_u64().unwrap_or(0),
                    wt["branch"].as_str().unwrap_or("-"),
                    &base[..base.len().min(10)],
                    wt["path"].as_str().unwrap_or("-")
                );
            }
        }
        Some("conflicts") if args.len() == 1 => {
            let v = ipc::reply(&Request::WorktreeConflicts)?;
            if v["ok"] != true {
                bail!("{}", v["error"].as_str().unwrap_or("request failed"));
            }
            print!("{}", conflict_report(&v));
            if !all_clear(&v) {
                bail!("not clear: shared paths or unchecked worktrees");
            }
        }
        Some("close") => {
            let ws = args
                .get(1)
                .context(USAGE)?
                .parse()
                .context("workspace id must be a number")?;
            let (mut remove_worktree, mut force) = (false, false);
            for a in &args[2..] {
                match a.as_str() {
                    "--remove" => remove_worktree = true,
                    "--force" => force = true,
                    _ => bail!("{USAGE}"),
                }
            }
            if force && !remove_worktree {
                bail!("--force only goes with --remove");
            }
            let v = ipc::reply(&Request::CloseWorkspace {
                ws,
                remove_worktree,
                force,
            })?;
            if v["ok"] != true {
                let error = v["error"].as_str().unwrap_or("request failed");
                match v["refusal"] == "work_loss" {
                    true => bail!("{error} (--force removes it anyway)"),
                    false => bail!("{error}"),
                }
            }
            if let Some(note) = v["note"].as_str() {
                println!("{note}");
            }
            println!(
                "closed workspace {ws}{}",
                if remove_worktree {
                    ", worktree removed (branch kept)"
                } else {
                    ", worktree kept"
                }
            );
        }
        _ => bail!("{USAGE}"),
    }
    Ok(())
}

fn absolute(path: String) -> Result<PathBuf> {
    let path = PathBuf::from(path);
    Ok(match path.is_absolute() {
        true => path,
        false => std::env::current_dir()?.join(path),
    })
}

/// `path` made absolute against this process's folder: the daemon refuses
/// relative ones.
pub(crate) fn absolute_str(path: &str) -> Result<String> {
    absolute(path.to_owned())?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("the folder is not valid UTF-8"))
}

const SEARCH_USAGE: &str = "usage: perch search [--fts] [--provider P] [--agent ID] [--pane N] \
[--workspace W] [--since WHEN] [--until WHEN] [--limit N] [--after CURSOR] [--json] WORDS...";

/// `perch search WORDS...`: full-text search over the stored agent history
/// (#29), newest first.
pub fn search(args: &[String]) -> Result<()> {
    let mut req = crate::proto::SearchReq::default();
    let mut words: Vec<&str> = Vec::new();
    let mut json_out = false;
    let mut it = args.iter();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    while let Some(a) = it.next() {
        let mut value = || {
            it.next()
                .with_context(|| format!("{a} needs a value\n{SEARCH_USAGE}"))
        };
        match a.as_str() {
            "--fts" => req.mode = Some("fts".into()),
            "--json" => json_out = true,
            "--provider" => req.provider = Some(value()?.clone()),
            "--agent" => req.agent = Some(value()?.clone()),
            "--pane" => req.pane = Some(pane_id(Some(value()?))?),
            "--workspace" | "-w" => req.workspace = Some(value()?.clone()),
            "--since" => req.since = Some(when(value()?, now_ms, false)?),
            "--until" => req.until = Some(when(value()?, now_ms, true)?),
            "--limit" => req.limit = Some(value()?.parse().context("--limit needs a number")?),
            "--after" => req.cursor = Some(value()?.clone()),
            "-h" | "--help" => {
                println!("{SEARCH_USAGE}");
                return Ok(());
            }
            "--" => words.extend(it.by_ref().map(String::as_str)),
            flag if flag.starts_with("--") => bail!("unknown option {flag}\n{SEARCH_USAGE}"),
            word => words.push(word),
        }
    }
    if words.is_empty() {
        bail!("{SEARCH_USAGE}");
    }
    req.query = words.join(" ");
    let v = ipc::request(&Request::Search(req))?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if v["ok"] != true {
        bail!("{}", v["error"].as_str().unwrap_or("search failed"));
    }
    let results = v["results"].as_array().cloned().unwrap_or_default();
    if results.is_empty() {
        println!("no matches");
    }
    let tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
    for r in &results {
        let s = |k: &str| crate::server::visible(r[k].as_str().unwrap_or(""));
        let place = match (r["workspace"]["name"].as_str(), r["pane"].as_u64()) {
            (Some(ws), Some(pane)) => format!("{} (pane {pane})", crate::server::visible(ws)),
            _ if r["closed"] == true => "closed".to_string(),
            _ => "not open".to_string(),
        };
        println!(
            "{}  {}  {}  {}  {}  event {}",
            local_time(r["ts"].as_u64().unwrap_or(0)),
            s("provider"),
            s("label"),
            place,
            s("kind"),
            r["event"]
        );
        println!(
            "    {}",
            marked(r["snippet"].as_str().unwrap_or(""), &r["marks"], tty)
        );
    }
    if let Some(next) = v["next"].as_str() {
        println!("more: perch search --after {next} ...");
    }
    Ok(())
}

/// A snippet with its UTF-16 `marks` shown as bold (on a terminal) or in
/// brackets, every other control or invisible character as `<U+XXXX>`.
const HISTORY_USAGE: &str =
    "usage: perch history export [--since CURSOR|YYYY-MM-DD] [--agent ID] --jsonl";

pub fn history(args: &[String]) -> Result<()> {
    use std::io::Write;

    let [action, options @ ..] = args else {
        bail!("{HISTORY_USAGE}");
    };
    if action != "export" {
        bail!("{HISTORY_USAGE}");
    }
    let mut req = crate::proto::HistoryExportReq::default();
    let mut jsonl = false;
    let mut args = options.iter();
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--since" if req.cursor.is_none() && req.since_ms.is_none() => {
                let since = args.next().context(HISTORY_USAGE)?;
                if since.starts_with("v1:") {
                    req.cursor = Some(since.clone());
                } else {
                    req.since_ms = Some(when(
                        since,
                        std::time::UNIX_EPOCH.elapsed()?.as_millis() as u64,
                        false,
                    )?);
                }
            }
            "--agent" if req.agent.is_none() => {
                req.agent = Some(args.next().context(HISTORY_USAGE)?.clone());
            }
            "--jsonl" => jsonl = true,
            _ => bail!("{HISTORY_USAGE}"),
        }
    }
    anyhow::ensure!(jsonl, "{HISTORY_USAGE}");

    let mut output = std::io::BufWriter::new(std::io::stdout().lock());
    loop {
        let reply = ipc::request(&Request::HistoryExport(req.clone()))?;
        anyhow::ensure!(reply["version"] == 1, "unsupported history export version");
        let records = reply["records"]
            .as_array()
            .context("missing history records")?;
        let cursor = reply["cursor"].as_str().context("missing history cursor")?;
        let more = reply["more"]
            .as_bool()
            .context("missing history continuation")?;
        for record in records {
            writeln!(output, "{record}")?;
        }
        let checkpoint = json!({"version": 1, "type": "checkpoint", "cursor": cursor});
        writeln!(output, "{checkpoint}")?;
        output.flush()?;
        if !more {
            return Ok(());
        }
        req.cursor = Some(cursor.into());
        req.since_ms = None;
    }
}

fn marked(snippet: &str, marks: &Value, tty: bool) -> String {
    let ranges: Vec<(u64, u64)> = marks
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| Some((m[0].as_u64()?, m[1].as_u64()?)))
                .collect()
        })
        .unwrap_or_default();
    let (open, close) = if tty {
        ("\x1b[1;4m", "\x1b[0m")
    } else {
        ("[", "]")
    };
    let mut out = String::new();
    let mut at = 0u64;
    let mut on = false;
    for c in snippet.chars() {
        let hit = ranges.iter().any(|&(s, e)| at >= s && at < e);
        if hit != on {
            out.push_str(if hit { open } else { close });
            on = hit;
        }
        out.push_str(&crate::server::visible(&c.to_string()));
        at += c.len_utf16() as u64;
    }
    if on {
        out.push_str(close);
    }
    out
}

/// Milliseconds since the epoch as local `YYYY-MM-DD HH:MM`.
fn local_time(ms: u64) -> String {
    let t = (ms / 1000) as libc::time_t;
    // SAFETY: localtime_r writes only into `tm`, which outlives the call.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min
    )
}

/// `--since` / `--until`: `YYYY-MM-DD` (local midnight; `--until` takes the
/// whole day) or a time back from now, `30m`, `12h`, `7d`.
fn when(value: &str, now_ms: u64, until: bool) -> Result<u64> {
    let bad = || anyhow::anyhow!("{value:?}: use YYYY-MM-DD or a span like 30m, 12h, 7d");
    if let Some(unit) = value.chars().last().filter(|c| "mhd".contains(*c)) {
        let n: u64 = value[..value.len() - 1].parse().map_err(|_| bad())?;
        let ms = n
            .checked_mul(match unit {
                'm' => 60_000,
                'h' => 3_600_000,
                _ => 86_400_000,
            })
            .ok_or_else(bad)?;
        return Ok(now_ms.saturating_sub(ms));
    }
    let parts: Vec<&str> = value.split('-').collect();
    let [y, m, d] = parts.as_slice() else {
        return Err(bad());
    };
    let (y, m, d): (i32, i32, i32) = (
        y.parse().map_err(|_| bad())?,
        m.parse().map_err(|_| bad())?,
        d.parse().map_err(|_| bad())?,
    );
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(bad());
    }
    // SAFETY: mktime reads and normalizes `tm`, a plain struct we own.
    let secs = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = y - 1900;
        tm.tm_mon = m - 1;
        tm.tm_mday = d + i32::from(until);
        tm.tm_isdst = -1;
        libc::mktime(&mut tm)
    };
    u64::try_from(secs).map(|s| s * 1000).map_err(|_| bad())
}

pub fn run(cmd: &str, args: &[String]) -> Result<()> {
    let from = ipc::own_pane();
    let token = ipc::own_token();
    match cmd {
        "spawn" => {
            let mut req = SpawnReq {
                from,
                token,
                ..Default::default()
            };
            let mut task = vec![];
            let mut it = args.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--name" | "-n" => req.name = it.next().cloned(),
                    "--preset" | "-p" => req.preset = it.next().cloned(),
                    "--cwd" => {
                        req.cwd = match it.next() {
                            Some(dir) => Some(absolute_str(dir)?),
                            None => None,
                        }
                    }
                    "--cmd" | "-c" => req.command = it.next().cloned(),
                    "--workspace" | "-w" => req.placement = Some("workspace".into()),
                    "--focus" | "-f" => req.focus = true,
                    _ => task.push(a.clone()),
                }
            }
            if !task.is_empty() {
                req.task = Some(task.join(" "));
            }
            let v = ipc::request(&Request::Spawn(req))?;
            println!("{}", v["pane"]["id"]);
        }
        "ls" | "list" => {
            let panes = list()?;
            if args.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string_pretty(&panes)?);
                return Ok(());
            }
            println!(
                "{:<4} {:<18} {:<12} {:<6} {:<16} MESSAGE",
                "ID", "NAME", "STATE", "PARENT", "WORKSPACE"
            );
            for p in panes {
                let s = |k: &str| {
                    p.get(k)
                        .map(|v| {
                            v.as_str().map(str::to_string).unwrap_or_else(|| {
                                if v.is_null() {
                                    "-".into()
                                } else {
                                    v.to_string()
                                }
                            })
                        })
                        .unwrap_or_default()
                };
                let mut msg = s("message");
                msg.truncate(50);
                println!(
                    "{:<4} {:<18} {:<12} {:<6} {:<16} {}",
                    s("id"),
                    s("name"),
                    s("state"),
                    s("parent"),
                    s("workspace"),
                    if msg == "-" { String::new() } else { msg }
                );
            }
        }
        "read" => {
            let pane = pane_id(args.first())?;
            let lines = args
                .iter()
                .position(|a| a == "--lines")
                .and_then(|i| args.get(i + 1))
                .and_then(|n| n.parse().ok());
            let v = ipc::request(&Request::Read {
                from,
                token,
                pane,
                lines,
            })?;
            if args.iter().any(|a| a == "--reply") {
                println!("{}", v["reply"].as_str().unwrap_or(""));
            } else {
                println!("{}", v["screen"].as_str().unwrap_or(""));
            }
        }
        "send" => {
            let pane = pane_id(args.first())?;
            let enter = !args.iter().any(|a| a == "--no-enter");
            let text: Vec<&str> = args[1..]
                .iter()
                .filter(|a| *a != "--no-enter")
                .map(String::as_str)
                .collect();
            ipc::request(&Request::Send {
                from,
                token,
                pane,
                text: text.join(" "),
                enter,
                in_pane: false,
            })?;
        }
        "close" => {
            let pane = pane_id(args.first())?;
            ipc::request(&Request::Close { from, token, pane })?;
        }
        "wait" => {
            let (mut any, mut timeout, mut ids) = (false, 3600u64, vec![]);
            let mut it = args.iter();
            while let Some(a) = it.next() {
                match a.as_str() {
                    "--any" => any = true,
                    "--timeout" => {
                        timeout = it
                            .next()
                            .and_then(|n| n.parse().ok())
                            .context("--timeout needs seconds")?
                    }
                    _ => ids.push(pane_id(Some(a))?),
                }
            }
            let (done, status) = wait(Some(ids), any, Duration::from_secs(timeout))?;
            for p in &status {
                println!(
                    "{:<4} {:<18} {}",
                    p["id"],
                    p["name"].as_str().unwrap_or("-"),
                    state(p)
                );
            }
            if !done {
                bail!("timed out");
            }
        }
        _ => bail!("unknown command {cmd}"),
    }
    Ok(())
}

/// `--daily HH:MM` / `--weekdays HH:MM` as a cron expression.
fn at_time(spec: &str, days: &str) -> Result<String> {
    let (h, m) = spec.split_once(':').context("expected HH:MM")?;
    let (h, m): (u32, u32) = (h.parse()?, m.parse()?);
    if h > 23 || m > 59 {
        bail!("{spec} is not a time of day");
    }
    Ok(format!("{m} {h} * * {days}"))
}

const SCHEDULE_USAGE: &str = "usage: perch schedule ls [--json]
       perch schedule add -n NAME (--cron 'M H D M W' | --daily HH:MM | --weekdays HH:MM | --hourly)
                          -p PRESET --cwd DIR [--disabled] PROMPT...
       perch schedule rm ID
       perch schedule run-now ID";

/// `perch schedule ls|add|rm|run-now` (#26).
pub fn schedule(args: &[String]) -> Result<()> {
    let Some(sub) = args.first() else {
        bail!(SCHEDULE_USAGE);
    };
    let rest = &args[1..];
    let id = |s: Option<&String>| -> Result<u64> {
        s.context("missing schedule id")?
            .parse()
            .context("schedule id must be a number")
    };
    match sub.as_str() {
        "ls" | "list" => {
            let v = ipc::request(&Request::ScheduleList)?;
            if rest.iter().any(|a| a == "--json") {
                println!("{}", serde_json::to_string_pretty(&v["schedules"])?);
                return Ok(());
            }
            let schedules = v["schedules"].as_array().cloned().unwrap_or_default();
            if schedules.is_empty() {
                println!("no schedules");
            }
            for s in schedules {
                let next = s["next_run"]
                    .as_u64()
                    .map_or_else(|| "-".into(), local_time);
                let last = s["runs"].get(0).map_or_else(
                    || "never ran".to_string(),
                    |r| {
                        format!(
                            "{} {}",
                            r["status"].as_str().unwrap_or("?"),
                            r["started_ms"]
                                .as_u64()
                                .map_or_else(String::new, local_time)
                        )
                    },
                );
                println!(
                    "{:>3}  {:<20} {:<16} {:<8} next {}  last {}{}",
                    s["id"],
                    s["name"].as_str().unwrap_or(""),
                    s["cron"].as_str().unwrap_or(""),
                    s["preset"].as_str().unwrap_or(""),
                    next,
                    last,
                    if s["enabled"] == false { "  (off)" } else { "" }
                );
            }
        }
        "add" => {
            let (mut name, mut cron, mut preset, mut cwd) = (None, None, None, None);
            let mut enabled = true;
            let mut prompt = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                let value = || rest.get(i + 1).cloned().context(SCHEDULE_USAGE);
                match rest[i].as_str() {
                    "-n" | "--name" => name = Some(value()?),
                    "--cron" => cron = Some(value()?),
                    "--daily" => cron = Some(at_time(&value()?, "*")?),
                    "--weekdays" => cron = Some(at_time(&value()?, "1-5")?),
                    "--hourly" => {
                        cron = Some("0 * * * *".into());
                        i += 1;
                        continue;
                    }
                    "-p" | "--preset" => preset = Some(value()?),
                    "--cwd" => cwd = Some(value()?),
                    "--disabled" => {
                        enabled = false;
                        i += 1;
                        continue;
                    }
                    "--" => {
                        prompt.extend(rest[i + 1..].iter().cloned());
                        break;
                    }
                    _ => {
                        prompt.push(rest[i].clone());
                        i += 1;
                        continue;
                    }
                }
                i += 2;
            }
            // Relative folders mean the caller's; the daemon needs it absolute.
            let cwd = std::path::absolute(cwd.context("--cwd DIR is required")?)?;
            let schedule = crate::proto::ScheduleSpec {
                id: None,
                name: name.context("-n NAME is required")?,
                cron: cron.context("--cron, --daily, --weekdays or --hourly is required")?,
                preset: preset.context("-p PRESET (an agent preset) is required")?,
                prompt: prompt.join(" "),
                cwd,
                enabled,
                rev: 0,
            };
            let v = ipc::request(&Request::ScheduleSave { schedule })?;
            let s = &v["schedule"];
            println!(
                "schedule {} added, next run {}",
                s["id"],
                s["next_run"]
                    .as_u64()
                    .map_or_else(|| "-".into(), local_time)
            );
        }
        "rm" | "remove" => {
            ipc::request(&Request::ScheduleDelete {
                id: id(rest.first())?,
                rev: None,
            })?;
            println!("removed");
        }
        "run-now" => {
            let v = ipc::request(&Request::ScheduleRun {
                id: id(rest.first())?,
                rev: None,
            })?;
            let run = &v["run"];
            match run["reason"].as_str() {
                Some(reason) => println!(
                    "run {}: {} ({reason})",
                    run["id"],
                    run["status"].as_str().unwrap_or("?")
                ),
                None => println!(
                    "run {}: {}, pane {}",
                    run["id"],
                    run["status"].as_str().unwrap_or("?"),
                    run["pane"]
                ),
            }
        }
        _ => bail!(SCHEDULE_USAGE),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_conflict_report_never_reads_an_unchecked_worktree_as_clean() {
        let v = json!({"workspaces": [
            {"workspace": 1, "branch": "a", "shared_paths": 7, "examples": ["x", "y"]},
            {"workspace": 2, "branch": "b", "shared_paths": 0, "examples": []},
            {"workspace": 3, "branch": "c", "shared_paths": 0, "examples": [], "error": "gone"},
        ]});
        let out = conflict_report(&v);
        assert!(out.contains("potential conflicts"), "{out}");
        assert!(out.contains("x, y (+5 more)"), "{out}");
        assert!(out.contains("not checked: workspace 3 (c): gone"), "{out}");
        assert!(!all_clear(&v));
        assert!(!all_clear(&json!({"workspaces": [v["workspaces"][2]]})));
        assert!(all_clear(&json!({"workspaces": [v["workspaces"][1]]})));
        let none = conflict_report(&json!({"workspaces": [v["workspaces"][2]]}));
        assert!(none.contains("in 0 checked worktree(s)"), "{none}");
        assert!(none.contains("not checked"), "{none}");
    }

    #[test]
    fn search_snippets_print_marks_and_no_control_characters() {
        let marks = json!([[4, 9], [13, 14]]);
        assert_eq!(
            marked("run cargo 😀 x\x1b[2J", &marks, false),
            "run [cargo] 😀 [x]<U+001B>[2J"
        );
        assert_eq!(marked("ab", &json!([[0, 2]]), true), "\x1b[1;4mab\x1b[0m");
        assert_eq!(marked("a\u{202e}b", &json!([]), false), "a<U+202E>b");
    }

    #[test]
    fn search_dates_and_spans() {
        let now = 10 * 86_400_000;
        assert_eq!(when("7d", now, false).unwrap(), 3 * 86_400_000);
        assert_eq!(when("30m", now, false).unwrap(), now - 1_800_000);
        assert!(when("99999999999999999d", now, false).is_err(), "overflow");
        let day = when("2026-12-03", now, false).unwrap();
        assert_eq!(when("2026-12-03", now, true).unwrap() - day, 86_400_000);
        assert!(local_time(day).starts_with("2026-12-03 00:00"));
        for bad in [
            "",
            "d",
            "x7d",
            "2026-13-01",
            "2026-12",
            "12/03/2026",
            "1969-01-01",
        ] {
            assert!(when(bad, now, false).is_err(), "{bad}");
        }
    }
}

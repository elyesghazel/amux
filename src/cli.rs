//! `perch spawn / ls / read / send / wait / close`: drive the perch you run in
//! from a shell or script. The MCP tools use the same functions.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::ipc::{self, Request, SpawnReq};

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
                    "--cwd" => req.cwd = it.next().cloned(),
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

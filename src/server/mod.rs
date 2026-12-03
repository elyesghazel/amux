//! Single-owner session server. The listener feeds socket traffic into the actor.

mod agents;
mod claude;
mod client;
mod listen;
mod session;
mod state;

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::config::Config;
use crate::ipc;
use crate::layout::PaneId;
use crate::proto::{ClientMsg, Request, ServerMsg};

pub use claude::claude_hooks_json;
use client::Client;
use state::Server;

type ClientId = u64;

enum ServerEvent {
    Attach(ClientId, Client),
    Detach(ClientId),
    Client(ClientId, ClientMsg),
    Output(PaneId, Vec<u8>),
    Exited(PaneId),
    Request(Request, Sender<Value>),
}

pub fn serve(env: String) -> Result<()> {
    let (cfg, warning) = Config::load()?;
    if let Some(warning) = warning {
        eprintln!("perch: {warning}");
    }
    let socket = ipc::socket_path(&env);
    serve_at(cfg, env, socket)
}

fn serve_at(cfg: Config, env: String, socket: PathBuf) -> Result<()> {
    ipc::ensure_socket_dir(&socket)?;
    let lifetime_lock = ipc::lock(&socket.with_extension("serve.lock"), true)?;
    // Bound the PTY-to-actor handoff as well. If the parser falls behind, the
    // reader waits for the actor, whose socket handoffs are all nonblocking.
    let (events, rx) = mpsc::sync_channel(64);
    let mut listener = listen::listen(&socket, events.clone())?;
    let claude = match claude::write_claude_files(&socket, &cfg.agents) {
        Ok(claude) => claude,
        Err(error) => {
            drop(rx);
            return Err(error).context("writing environment Claude files");
        }
    };
    let mut server = Server::new(cfg, events, socket, env, claude);
    let final_reply = run(&mut server, rx);
    listener.stop();
    drop(server);
    drop(lifetime_lock);
    if let Some((reply, response)) = final_reply {
        let _ = reply.send(response);
    }
    Ok(())
}

fn run(server: &mut Server, events: Receiver<ServerEvent>) -> Option<(Sender<Value>, Value)> {
    const TICK: Duration = Duration::from_millis(100);
    const OUTPUT_INTERVAL: Duration = Duration::from_millis(8);
    let mut next_tick = Instant::now() + TICK;
    let mut next_output = Instant::now() + OUTPUT_INTERVAL;
    loop {
        let now = Instant::now();
        if now >= next_output {
            server.flush_streams(now);
            next_output = now + OUTPUT_INTERVAL;
        }
        if now >= next_tick {
            server.tick();
            next_tick = now + TICK;
        }
        server.resize_due(Instant::now());
        let deadline = next_tick
            .min(next_output)
            .min(server.next_due().unwrap_or(next_tick));
        match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ServerEvent::Attach(id, client)) => server.attach(id, client),
            Ok(ServerEvent::Detach(id)) => server.detach(id),
            Ok(ServerEvent::Client(id, message)) if server.has_client(id) => match message {
                ClientMsg::Input { pane, bytes } => {
                    server.client_input(id, pane, &bytes, Instant::now())
                }
                ClientMsg::Subscribe { panes } => server.subscribe(id, panes),
                ClientMsg::Unsubscribe { panes } => server.unsubscribe(id, panes),
                ClientMsg::ResizeReport(report) => server.resize(id, report, Instant::now()),
                ClientMsg::Focus {
                    pane,
                    window_focused,
                } => server.client_focus(id, pane, window_focused, Instant::now()),
                ClientMsg::AckRing { pane, dismiss } => server.ack_ring(id, pane, dismiss),
                ClientMsg::Cmd {
                    id: request,
                    command,
                } => {
                    let result = server.command(id, command).map(|()| Value::Null);
                    server.send_to(
                        id,
                        ServerMsg::Reply {
                            id: request,
                            result,
                        },
                    );
                }
                ClientMsg::Request { id: request, req } => {
                    let response = server.request(req);
                    server.send_to(
                        id,
                        ServerMsg::Reply {
                            id: request,
                            result: Ok(response),
                        },
                    );
                }
                ClientMsg::ConfigSet { cfg } => server.update_config(*cfg),
                ClientMsg::Hello { .. } => server.send_to(
                    id,
                    ServerMsg::Error {
                        message: "already attached".into(),
                    },
                ),
            },
            Ok(ServerEvent::Client(..)) => {}
            Ok(ServerEvent::Output(pane, bytes)) => server.output(pane, bytes),
            Ok(ServerEvent::Exited(pane)) => server.exited(pane),
            Ok(ServerEvent::Request(Request::KillServer, reply)) => {
                return Some((reply, json!({"ok": true})));
            }
            Ok(ServerEvent::Request(req, reply)) => {
                let response = server.request(req);
                if server.should_exit() {
                    return Some((reply, response));
                }
                let _ = reply.send(response);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
        }
        if server.should_exit() {
            return None;
        }
    }
}

#[cfg(test)]
mod tests;

//! Single-owner session server. The listener feeds socket traffic into the actor.

mod agent;
pub(crate) use agent::{suggestion_label, summary};
mod agent_panes;
mod agents;
mod chats;
mod claude;
mod client;
mod composer;
mod connector;
mod continuation;
mod cron;
mod dictation;
mod files;
#[cfg(test)]
mod fork_history;
mod handoff;
mod history;
mod install;
mod listen;
mod mcp_servers;
mod memory;
mod peer;
mod ports;
mod profiles;
mod providers;
mod push;
mod queue;
mod reaper;
mod remote;
mod remote_access;
mod resume;
mod rooms;
mod schedules;
mod search;
mod session;
mod setup;
mod state;
mod store;
mod tailscale;
mod threads;
mod trust;
mod usage;
mod watchers;
mod web;
mod worktree;
mod worktree_env;

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::config::Config;
use crate::ipc;
use crate::layout::PaneId;
use crate::proto::{ClientMsg, Request, ServerMsg};

pub use agent::visible;
pub use claude::claude_hooks_json;
use client::Client;
pub use files::percent_encode;
use remote::Remote;
use state::Server;

type ClientId = u64;

enum ServerEvent {
    Attach(ClientId, Client),
    Detach(ClientId),
    Client(ClientId, ClientMsg),
    Output(PaneId, Vec<u8>),
    Exited(PaneId),
    Request(Request, Sender<Value>),
    /// A device was revoked: drop its connections.
    Revoked(String),
    /// Remote access was turned off: drop every paired device's connection.
    DropRemote,
    /// The pids of the processes the panes started.
    PanePids(Sender<Vec<u32>>),
    /// The pane a port preview capability belongs to, and its first process (#47).
    PreviewTarget(String, Sender<Option<(PaneId, u32)>>),
    /// The folder files for an agent pane go to and come from.
    AgentFolder(PaneId, Sender<Option<files::AgentFolder>>),
    /// One line from an agent pane's process (pane, process generation).
    AgentLine(PaneId, u64, agent::Line),
    /// An agent pane's process closed its output.
    AgentExited(PaneId, u64),
    /// A worker thread finished a git worktree step (#40).
    Worktree(Box<worktree::Job>),
    /// A worker thread finished a watcher step (#30).
    Watcher(Box<watchers::Job>),
    /// `POST /hook/<id>` from the TCP listener.
    Webhook(watchers::Hook, Sender<u16>, watchers::HookPermit),
    /// A tool call of a remote MCP client (#39).
    Connector(connector::Call, Sender<Result<Value, String>>),
    /// A connector client was revoked: drop its waiting tasks.
    ConnectorRevoked(String),
    /// A search finished for a client's `request{id}`.
    SearchDone(ClientId, u64, Value),
    /// The setup checks of a client's request finished (#35).
    SetupDone(ClientId, u64, serde_json::Value),
    /// A provider download was checked and unpacked, or failed (#79).
    ProviderFetched(ClientId, u64, Box<install::Plan>, Result<String, String>),
}

#[cfg(target_os = "linux")]
const DAEMON_COMM: &std::ffi::CStr = c"perch:daemon";

/// `local` is the auto-started daemon, which never opens TCP.
pub fn serve(env: String, local: bool) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: DAEMON_COMM points to a static NUL-terminated thread name.
        let result = unsafe { libc::prctl(libc::PR_SET_NAME, DAEMON_COMM.as_ptr(), 0, 0, 0) };
        if result != 0 {
            return Err(std::io::Error::last_os_error()).context("marking the daemon process");
        }
    }
    let (cfg, warning) = Config::load()?;
    if let Some(warning) = warning {
        eprintln!("perch: {warning}");
    }
    let socket = ipc::socket_path(&env);
    // `perch serve` keeps paired devices even without a listener, so remote
    // access can be turned on at runtime (#64).
    let devices = match opens_devices(local) {
        true => Some(remote::devices_path()?),
        false => {
            if cfg.server.listen.is_some() {
                eprintln!("perch: auto-started daemon, not opening [server] listen");
            }
            None
        }
    };
    // Agent panes keep their events here and come back after a restart. A
    // store that can't be opened leaves agents working, in memory only.
    let store = ipc::private_state_dir()
        .map(|dir| store::Store::path(&dir, &env))
        .and_then(|path| store::Store::open(&path));
    let store = match store {
        Ok(store) => Some(store),
        Err(error) => {
            eprintln!(
                "perch: agent store unavailable, agent history won't survive a restart: {error:#}"
            );
            None
        }
    };
    serve_at(
        cfg,
        env,
        socket,
        devices,
        store,
        crate::config::config_path(),
    )
}

/// Whether a daemon keeps paired devices and may open TCP: `perch serve`
/// does, the auto-started local daemon never does.
fn opens_devices(local: bool) -> bool {
    !local
}

/// With `devices`, open `[server] listen` (if set) and keep paired devices
/// there; remote access from Settings writes `config` (#64).
fn serve_at(
    cfg: Config,
    env: String,
    socket: PathBuf,
    devices: Option<PathBuf>,
    store: Option<store::Store>,
    config: PathBuf,
) -> Result<()> {
    let tcp = match (&cfg.server.listen, &devices) {
        (Some(listen), Some(_)) => Some(remote::parse_listen(listen)?),
        _ => None,
    };
    // The remote MCP connector (#39): `perch serve` only, its own listener.
    let connector = match (&cfg.connector.listen, &devices) {
        (Some(listen), Some(devices)) => {
            let addr = connector::parse_listen(listen)?;
            let store = connector::store_path(devices, &env);
            Some((
                addr,
                Arc::new(connector::Connector::open(&cfg.connector, addr, &store)?),
            ))
        }
        _ => None,
    };
    ipc::ensure_socket_dir(&socket)?;
    let lifetime_lock = ipc::lock(&socket.with_extension("serve.lock"), true)?;
    // Persona files of a daemon that was killed (#34); the lock makes this
    // the only daemon on the socket.
    let _ = std::fs::remove_dir_all(profiles::prompt_dir(&socket));
    // Before any pane starts: orphans of pane processes come back to the
    // daemon, so the pane check still sees a process that detached (#68).
    if let Err(error) = reaper::enable() {
        eprintln!(
            "perch: not a child subreaper ({error}): a process that detaches from a pane \
             with setsid is no longer seen as inside it"
        );
    }
    let tcp = match tcp {
        Some(addr) => Some(TcpListener::bind(addr).with_context(|| {
            format!(
                "binding [server] listen = \"{addr}\" (config.toml is shared by every perch \
                 environment that reads it; another one may hold this port)"
            )
        })?),
        None => None,
    };
    let remote = match &devices {
        Some(devices) => Some(Arc::new(Remote::open(&cfg.server, devices)?)),
        None => None,
    };
    // Bound the PTY-to-actor handoff as well. If the parser falls behind, the
    // reader waits for the actor, whose socket handoffs are all nonblocking.
    let (events, rx) = mpsc::sync_channel(64);
    let scratch = socket.with_file_name(format!("dictation-{env}"));
    let files = Arc::new(files::Files::new(&cfg.server).with_dictation(
        dictation::Dictation::open(&cfg.dictation, scratch, &crate::config::config_path()),
    ));
    let mut shared = listen::Shared {
        files: Arc::clone(&files),
        ports: Arc::default(),
        events: events.clone(),
        ids: Arc::new(AtomicU64::new(1)),
        access: None,
        connector: connector.as_ref().map(|(_, c)| Arc::clone(c)),
    };
    let access = match (&remote, &devices) {
        (Some(remote), Some(devices)) => {
            let state = devices.with_file_name(format!("remote-{env}.json"));
            let access = Arc::new(remote_access::RemoteAccess::new(
                &cfg,
                Arc::clone(remote),
                config.clone(),
                state,
                &shared,
            ));
            if let Some(tcp) = tcp {
                access.start(tcp, cfg.server.public_url.as_deref())?;
            }
            Some(access)
        }
        _ => None,
    };
    shared.access = access.clone();
    let mut listener = match listen::listen(&socket, shared) {
        Ok(listener) => listener,
        Err(error) => {
            if let Some(access) = &access {
                access.shutdown();
            }
            return Err(error);
        }
    };
    let mut connector_listener = None;
    if let Some((addr, connector)) = &connector {
        let opened = TcpListener::bind(addr)
            .with_context(|| format!("binding [connector] listen = \"{addr}\""))
            .and_then(|tcp| listen::listen_connector(tcp, Arc::clone(connector), events.clone()));
        match opened {
            Ok(opened) => connector_listener = Some(opened),
            Err(error) => {
                listener.stop();
                if let Some(access) = &access {
                    access.shutdown();
                }
                return Err(error);
            }
        }
    }
    let claude = match claude::write_claude_files(&socket, &cfg.agents) {
        Ok(claude) => claude,
        Err(error) => {
            if let Some(access) = &access {
                access.shutdown();
            }
            drop(rx);
            return Err(error).context("writing environment Claude files");
        }
    };
    let mut server = Server::new(cfg, events, socket, env, claude);
    server.config_file = config;
    match ipc::private_state_dir() {
        Ok(dir) => {
            server.trust = trust::TrustedFolders::open(trust::TrustedFolders::path(&dir));
            server.push = push::Push::open(&dir, &server.env);
            match memory::Memory::open(dir.join(format!("memory-{}", server.env))) {
                Ok(memory) => server.memory = memory,
                Err(error) => eprintln!("perch: agent memory unavailable: {error}"),
            }
        }
        Err(error) => {
            eprintln!("perch: no trusted folders, agents load user settings only: {error:#}")
        }
    }
    if let Some(remote) = &remote {
        server.watchers.hooks = Arc::clone(&remote.hooks);
    }
    if let Some(store) = store {
        server.restore_agents(store);
    }
    let final_reply = run(&mut server, rx, remote.as_deref());
    files.stop();
    if let Some(mut connector) = connector_listener {
        connector.stop();
    }
    listener.stop();
    if let Some(access) = &access {
        access.shutdown();
    }
    drop(server);
    drop(lifetime_lock);
    if let Some((reply, response)) = final_reply {
        let _ = reply.send(response);
    }
    Ok(())
}

fn run(
    server: &mut Server,
    events: Receiver<ServerEvent>,
    remote: Option<&Remote>,
) -> Option<(Sender<Value>, Value)> {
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
            Ok(ServerEvent::Attach(id, client)) => {
                // Revoking removes the device before announcing it, so a
                // handshake that raced the revoke is caught here.
                let revoked = client
                    .device()
                    .is_some_and(|device| !remote.is_some_and(|remote| remote.active(device)));
                if !revoked {
                    server.attach(id, client);
                }
            }
            Ok(ServerEvent::Revoked(device)) => server.drop_device(&device),
            Ok(ServerEvent::DropRemote) => server.drop_devices(),
            Ok(ServerEvent::PanePids(reply)) => {
                let _ = reply.send(server.pane_pids());
            }
            Ok(ServerEvent::PreviewTarget(cap, reply)) => {
                let _ = reply.send(server.preview_target(&cap));
            }
            Ok(ServerEvent::AgentFolder(pane, reply)) => {
                let _ = reply.send(server.agent_folder(pane));
            }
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
                } => server.client_cmd(id, request, command),
                ClientMsg::Request {
                    id: request,
                    req: Request::Search(search),
                } => {
                    // Stored history holds every agent's tool output: a
                    // process in a pane must not read other agents' history.
                    let refused = server
                        .client_in_pane(id)
                        .then(|| json!({"ok": false, "error": state::IN_PANE}));
                    if let Some(response) = refused
                        .or_else(|| server.search_async(search, search::Reply::Client(id, request)))
                    {
                        server.send_to(
                            id,
                            ServerMsg::Reply {
                                id: request,
                                result: Ok(response),
                            },
                        );
                    }
                }
                ClientMsg::Request {
                    id: request,
                    req: Request::SetupStatus,
                } => server.setup_status(id, request),
                ClientMsg::Request {
                    id: request,
                    req: Request::Providers,
                } => server.providers_status(id, request),
                ClientMsg::Request {
                    id: request,
                    req: Request::ProviderSuggest,
                } => server.provider_suggest(id, request),
                ClientMsg::Request {
                    id: request,
                    req:
                        Request::ProviderInstall {
                            package,
                            runtime,
                            model,
                            base_url,
                            confirm,
                        },
                } => server.provider_install(
                    id,
                    request,
                    install::InstallAsk {
                        package,
                        runtime,
                        model,
                        base_url,
                    },
                    confirm,
                ),
                ClientMsg::Request {
                    id: request,
                    req:
                        req @ (Request::DictationSetup
                        | Request::DictationInstall { .. }
                        | Request::DictationCancel
                        | Request::DictationRemove { .. }),
                } => server.dictation_request(id, request, req),
                ClientMsg::Request {
                    id: request,
                    req: Request::Memory(req),
                } => {
                    let result = server.memory_request(id, req);
                    server.send_to(
                        id,
                        ServerMsg::Reply {
                            id: request,
                            result: Ok(result),
                        },
                    );
                }
                ClientMsg::Request {
                    id: request,
                    req: req @ Request::PushSubscribe { .. },
                } => {
                    // Bound to the paired device, so revoking it stops its rings.
                    let result = if server.client_in_pane(id) {
                        json!({"ok": false, "error": state::IN_PANE})
                    } else {
                        let device = server.client_device(id);
                        server.notify_request(req, device)
                    };
                    server.send_to(
                        id,
                        ServerMsg::Reply {
                            id: request,
                            result: Ok(result),
                        },
                    );
                }
                ClientMsg::Request {
                    id: request,
                    mut req,
                } => {
                    if let Request::Send { in_pane, .. } = &mut req {
                        *in_pane = server.client_in_pane(id);
                    }
                    if req.refused_in_pane() && server.client_in_pane(id) {
                        let error = worktree::in_pane_error(&req);
                        server.send_to(
                            id,
                            ServerMsg::Reply {
                                id: request,
                                result: Ok(json!({"ok": false, "error": error})),
                            },
                        );
                    } else {
                        server.answer(req, worktree::Reply::Req(id, request));
                    }
                }
                ClientMsg::ConfigSet { cfg } => server.config_set(id, *cfg),
                ClientMsg::AgentSubscribe { panes } => server.agent_subscribe(id, panes),
                ClientMsg::AgentUnsubscribe { panes } => server.agent_unsubscribe(id, panes),
                ClientMsg::ScheduleSubscribe => server.schedule_subscribe(id),
                ClientMsg::WatcherSubscribe => server.watcher_subscribe(id),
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
            Ok(ServerEvent::AgentLine(pane, generation, line)) => {
                server.agent_line(pane, generation, line)
            }
            Ok(ServerEvent::AgentExited(pane, generation)) => server.agent_exited(pane, generation),
            Ok(ServerEvent::Request(Request::KillServer, reply)) => {
                return Some((reply, json!({"ok": true})));
            }
            Ok(ServerEvent::Request(req, reply)) if worktree::is_async(&req) => {
                server.answer(req, worktree::Reply::Socket(reply))
            }
            Ok(ServerEvent::Worktree(job)) => server.worktree_done(*job),
            Ok(ServerEvent::Watcher(job)) => server.watcher_done(*job),
            Ok(ServerEvent::Webhook(hook, reply, _permit)) => {
                let _ = reply.send(server.webhook(hook));
            }
            Ok(ServerEvent::Connector(call, reply)) => {
                let _ = reply.send(server.connector_call(call));
            }
            Ok(ServerEvent::ProviderFetched(client, request, plan, result)) => {
                server.provider_fetched(client, request, &plan, result)
            }
            Ok(ServerEvent::ConnectorRevoked(client)) => server.connector_revoked(&client),
            Ok(ServerEvent::Request(Request::HistoryExport(req), reply)) => {
                let result = match &server.store {
                    Some(store) => history::page(store, req)
                        .unwrap_or_else(|e| json!({"ok": false, "error": e.to_string()})),
                    None => json!({"ok": false, "error": "agent history storage is unavailable"}),
                };
                let _ = reply.send(result);
            }
            Ok(ServerEvent::Request(Request::Search(search), reply)) => {
                if let Some(response) =
                    server.search_async(search, search::Reply::Line(reply.clone()))
                {
                    let _ = reply.send(response);
                }
            }
            Ok(
                ServerEvent::SearchDone(client, request, response)
                | ServerEvent::SetupDone(client, request, response),
            ) => {
                if server.has_client(client) {
                    server.send_to(
                        client,
                        ServerMsg::Reply {
                            id: request,
                            result: Ok(response),
                        },
                    );
                }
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
mod acp_tests;
#[cfg(test)]
mod chats_tests;
#[cfg(test)]
mod composer_tests;
#[cfg(test)]
mod model_tests;
#[cfg(test)]
mod modes_tests;
#[cfg(test)]
mod queue_tests;
#[cfg(test)]
mod tests;

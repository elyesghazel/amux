//! The local socket (WebSocket attachments and legacy line-JSON requests) and
//! the optional loopback TCP listener for paired devices.

use std::collections::{HashMap, VecDeque};
use std::io::{self, BufRead, BufReader, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tungstenite::handshake::server::{ErrorResponse, Request as HttpRequest, Response};
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tungstenite::{Error, Message, WebSocket};

use crate::auth::{Device, Scope};
use crate::ipc;
use crate::proto::{ClientMsg, NotifyMsg, PROTOCOL_VERSION, Request, ServerMsg};
use crate::transport::{self, HANDSHAKE_TIMEOUT, Stream};

use super::client::{CLIENT_TIMEOUT, Client};
use super::connector::{self, Connector};
use super::dictation;
use super::files::{self, Files, Peer, Refusal};
use super::remote::{self, Auth, Head, Remote};
use super::remote_access::{self, Caller, RemoteAccess};
use super::web::{self, Incoming, Prefixed};
use super::{ClientId, ServerEvent};

const SOCKET_POLL: Duration = Duration::from_millis(2);
const PING_INTERVAL: Duration = Duration::from_secs(10);
/// Concurrent authenticated TCP sessions.
pub(super) const MAX_TCP_SESSIONS: usize = 32;
/// Concurrent sessions of one device, so one token cannot take every slot.
pub(super) const MAX_DEVICE_SESSIONS: usize = 8;
/// Sessions view-only devices may hold together. The rest stay free for
/// full-scope devices.
pub(super) const MAX_VIEW_SESSIONS: usize = 24;
/// Concurrent TCP connections that have not authenticated yet: handshakes,
/// pairing requests and browser upgrades waiting for their `hello`. A new
/// connection closes an older one when this is full, so slow clients cannot
/// lock paired devices out. Connections still sending their HTTP head go
/// first, so a flood of idle connections cannot starve requests in progress.
pub(super) const MAX_PRE_AUTH: usize = 64;
/// Time a TCP connection has to send its complete HTTP request head.
pub(super) const HEAD_DEADLINE: Duration = if cfg!(test) {
    Duration::from_secs(1)
} else {
    Duration::from_secs(2)
};
/// Total time a TCP connection has to authenticate or finish pairing.
pub(super) const PRE_AUTH_DEADLINE: Duration = if cfg!(test) {
    Duration::from_secs(3)
} else {
    Duration::from_secs(10)
};
/// Frame and message limit until a connection has authenticated.
const PRE_AUTH_MAX_MESSAGE: usize = 64 * 1024;

/// A served WebSocket. A TCP head read before the handshake is replayed
/// through the prefix; Unix sockets start with an empty one.
type Socket = WebSocket<Prefixed<Stream>>;

fn stream(socket: &Socket) -> &Stream {
    socket.get_ref().get_ref()
}

/// What every connection handler needs.
#[derive(Clone)]
pub struct Shared {
    pub events: SyncSender<ServerEvent>,
    pub ids: Arc<AtomicU64>,
    /// Remote access from Settings (#64); None for the auto-started daemon.
    pub access: Option<Arc<RemoteAccess>>,
    pub files: Arc<Files>,
    /// Port previews (#47).
    pub ports: Arc<super::ports::Ports>,
    /// The remote MCP connector (#39), when `[connector] listen` is set.
    pub connector: Option<Arc<Connector>>,
}

impl Shared {
    fn next_id(&self) -> ClientId {
        self.ids.fetch_add(1, Ordering::Relaxed)
    }
}

pub struct Listener {
    path: Option<PathBuf>,
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How long stopping waits for running connections to finish.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Accept on a nonblocking listener until stopped. `accept` returns `None` for
/// a peer that must be dropped.
fn accept_loop<T: Send + 'static>(
    mut accept: impl FnMut() -> io::Result<Option<T>> + Send + 'static,
    handle: impl Fn(T) + Send + Sync + 'static,
    max_workers: usize,
    shutdown: Receiver<()>,
) -> JoinHandle<()> {
    let handle = Arc::new(handle);
    thread::spawn(move || {
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        loop {
            workers.retain(|worker| !worker.is_finished());
            if shutdown.try_recv().is_ok() {
                break;
            }
            match accept() {
                Ok(Some(stream)) if workers.len() < max_workers => {
                    let handle = Arc::clone(&handle);
                    workers.push(thread::spawn(move || handle(stream)));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    if shutdown.recv_timeout(Duration::from_millis(20)).is_ok() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        // Deliver replies to outstanding legacy requests, including kill-server.
        // The actor closes WebSockets and drops pending request senders on exit.
        // A worker stuck in a read that never returns (a file transfer from a
        // hung filesystem) is left behind rather than holding up shutdown.
        let until = Instant::now() + SHUTDOWN_GRACE;
        while workers.iter().any(|worker| !worker.is_finished()) && Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
        }
        for worker in workers.into_iter().filter(JoinHandle::is_finished) {
            let _ = worker.join();
        }
    })
}

/// The daemon holds its lifetime lock through bind, service and unlink.
pub fn listen(path: &Path, shared: Shared) -> Result<Listener> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.file_type().is_socket(),
                "{} is not a socket",
                path.display()
            );
            match UnixStream::connect(path) {
                Ok(_) => anyhow::bail!("perch is already serving {}", path.display()),
                Err(error) if ipc::daemon_missing(&error) => std::fs::remove_file(path)?,
                Err(error) => {
                    return Err(error).with_context(|| format!("checking {}", path.display()));
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("checking {}", path.display())),
    }
    let listener =
        UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    if let Err(error) = listener.set_nonblocking(true) {
        let _ = std::fs::remove_file(path);
        return Err(error.into());
    }
    let (stop, shutdown) = mpsc::channel();
    let thread = accept_loop(
        move || {
            listener
                .accept()
                .map(|(stream, _)| same_user(&stream).then_some(stream))
        },
        move |stream| {
            let id = shared.next_id();
            let _ = serve_connection(stream, id, &shared);
        },
        usize::MAX,
        shutdown,
    );
    Ok(Listener {
        path: Some(path.to_path_buf()),
        stop: Some(stop),
        thread: Some(thread),
    })
}

/// Budgets for TCP connections: unauthenticated connections and sessions are
/// counted separately.
struct Gate {
    pending: Mutex<VecDeque<Pending>>,
    sessions: Mutex<Sessions>,
    next: AtomicU64,
}

/// Authenticated sessions: in total, of view-only devices and per device.
#[derive(Default)]
struct Sessions {
    total: usize,
    view: usize,
    devices: HashMap<String, usize>,
}

impl Sessions {
    fn reserve(&mut self, device: &Device) -> Result<(), &'static str> {
        let view = device.scope == Scope::View;
        let own = self.devices.get(&device.id).copied().unwrap_or(0);
        if self.total >= MAX_TCP_SESSIONS {
            return Err("too many connections");
        }
        if own >= MAX_DEVICE_SESSIONS {
            return Err("too many sessions for this device");
        }
        if view && self.view >= MAX_VIEW_SESSIONS {
            return Err("too many view-only sessions");
        }
        self.total += 1;
        self.view += usize::from(view);
        *self.devices.entry(device.id.clone()).or_default() += 1;
        Ok(())
    }

    fn release(&mut self, device: &str, view: bool) {
        self.total -= 1;
        self.view -= usize::from(view);
        if let Some(count) = self.devices.get_mut(device) {
            *count -= 1;
            if *count == 0 {
                self.devices.remove(device);
            }
        }
    }
}

/// An unauthenticated connection and the instants it is closed.
struct Pending {
    id: u64,
    deadline: Instant,
    /// Set until the HTTP request head has been read.
    head_deadline: Option<Instant>,
    stream: TcpStream,
}

impl Pending {
    fn live(&self, now: Instant) -> bool {
        now < self.deadline && self.head_deadline.is_none_or(|head| now < head)
    }
}

impl Gate {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(VecDeque::new()),
            sessions: Mutex::new(Sessions::default()),
            next: AtomicU64::new(0),
        })
    }

    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        self.sessions
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn pending(&self) -> MutexGuard<'_, VecDeque<Pending>> {
        self.pending
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Register a new connection. When the budget is full, close the oldest
    /// one still sending its HTTP head, or else the oldest one overall.
    fn admit(self: &Arc<Self>, stream: &TcpStream) -> io::Result<Ticket> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let entry = Pending {
            id,
            deadline: now + PRE_AUTH_DEADLINE,
            head_deadline: Some(now + HEAD_DEADLINE),
            stream: stream.try_clone()?,
        };
        let mut pending = self.pending();
        if pending.len() >= MAX_PRE_AUTH {
            let victim = pending
                .iter()
                .position(|entry| entry.head_deadline.is_some())
                .unwrap_or(0);
            if let Some(victim) = pending.remove(victim) {
                let _ = victim.stream.shutdown(Shutdown::Both);
            }
        }
        pending.push_back(entry);
        Ok(Ticket {
            gate: Arc::clone(self),
            id,
        })
    }

    /// Close unauthenticated connections past their deadline. Shutdown wakes a
    /// worker blocked in any read or write.
    fn expire(&self, now: Instant) {
        self.pending().retain(|entry| {
            let live = entry.live(now);
            if !live {
                let _ = entry.stream.shutdown(Shutdown::Both);
            }
            live
        });
    }
}

/// The unauthenticated slot of one connection, released on drop.
struct Ticket {
    gate: Arc<Gate>,
    id: u64,
}

impl Ticket {
    /// The HTTP request head is complete: only the total deadline applies now,
    /// and eviction prefers connections that have not got this far.
    fn head_read(&self) {
        if let Some(entry) = self
            .gate
            .pending()
            .iter_mut()
            .find(|entry| entry.id == self.id)
        {
            entry.head_deadline = None;
        }
    }

    /// Give up the unauthenticated slot, and its deadline with it. `false`
    /// when the connection was already closed (deadline or eviction).
    fn release(&self) -> bool {
        let mut pending = self.gate.pending();
        let index = pending.iter().position(|entry| entry.id == self.id);
        index.and_then(|index| pending.remove(index)).is_some()
    }

    /// Trade the unauthenticated slot for a session slot of `device`. Fails
    /// when the connection was already closed (deadline or eviction) or a
    /// session budget is full.
    fn promote(self, device: &Device) -> Result<SessionSlot, &'static str> {
        if !self.release() {
            return Err("too many connections");
        }
        self.gate.sessions().reserve(device)?;
        Ok(SessionSlot {
            gate: Arc::clone(&self.gate),
            device: device.id.clone(),
            view: device.scope == Scope::View,
        })
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.gate.pending().retain(|entry| entry.id != self.id);
    }
}

/// One of the authenticated TCP sessions, released on drop.
struct SessionSlot {
    gate: Arc<Gate>,
    device: String,
    view: bool,
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.gate.sessions().release(&self.device, self.view);
    }
}

/// Serve paired devices on an already bound loopback listener.
pub fn listen_tcp(listener: TcpListener, shared: Shared, remote: Arc<Remote>) -> Result<Listener> {
    listener.set_nonblocking(true)?;
    let (stop, shutdown) = mpsc::channel();
    let gate = Gate::new();
    let thread = accept_loop(
        move || {
            // The loop polls at least every 20 ms, which bounds deadline overshoot.
            gate.expire(Instant::now());
            let (stream, peer) = listener.accept()?;
            if !peer.ip().is_loopback() {
                return Ok(None);
            }
            Ok(gate.admit(&stream).ok().map(|ticket| (stream, ticket)))
        },
        move |(stream, ticket)| {
            let id = shared.next_id();
            let _ = serve_tcp(stream, ticket, id, &shared, &remote);
        },
        // The gate bounds workers: evicted and expired ones exit at once.
        usize::MAX,
        shutdown,
    );
    Ok(Listener {
        path: None,
        stop: Some(stop),
        thread: Some(thread),
    })
}

/// Connections the connector serves at once; more are closed at once.
const CONNECTOR_WORKERS: usize = 16;
/// The whole of one connector request, however slowly it trickles in.
const CONNECTOR_DEADLINE: Duration = Duration::from_secs(15);

/// The remote connector's own listener (#39): loopback peers only, one
/// request per connection.
pub fn listen_connector(
    listener: TcpListener,
    connector: Arc<Connector>,
    events: SyncSender<ServerEvent>,
) -> Result<Listener> {
    listener.set_nonblocking(true)?;
    let (stop, shutdown) = mpsc::channel();
    let thread = accept_loop(
        move || {
            let (stream, peer) = listener.accept()?;
            Ok(peer.ip().is_loopback().then_some(stream))
        },
        move |stream| {
            let _ = serve_connector(stream, &connector, &events);
        },
        CONNECTOR_WORKERS,
        shutdown,
    );
    Ok(Listener {
        path: None,
        stop: Some(stop),
        thread: Some(thread),
    })
}

/// Reads until a deadline, so a trickling client can't hold a worker.
struct Deadline<'a> {
    stream: &'a TcpStream,
    until: Instant,
}

impl io::Read for Deadline<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        io::Read::read(&mut self.stream, buf)
    }
}

fn serve_connector(
    stream: TcpStream,
    connector: &Connector,
    events: &SyncSender<ServerEvent>,
) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let reader = Deadline {
        stream: &stream,
        until: Instant::now() + CONNECTOR_DEADLINE,
    };
    let response = match Connector::read(reader) {
        Ok(request) => {
            let tool = |call: connector::Call| {
                let (reply, answer) = mpsc::channel();
                events
                    .try_send(ServerEvent::Connector(call, reply))
                    .map_err(|_| "perch is busy; try again".to_string())?;
                // Long enough that a busy daemon still answers: a client that
                // gives up would hand the same task again.
                answer
                    .recv_timeout(CONNECTOR_DEADLINE)
                    .map_err(|_| "perch did not answer in time".to_string())?
            };
            connector.handle(&request, &tool)
        }
        Err(response) => response,
    };
    response.write(&stream)?;
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

fn serve_connection(stream: UnixStream, id: ClientId, shared: &Shared) -> Result<()> {
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    match first_byte(&stream)? {
        Some(b'{') => legacy(stream, shared),
        // An HTTP request: a WebSocket upgrade, or a file transfer.
        Some(b'G' | b'P') => {
            // Decided once per connection: a process can't move into a pane
            // that started after it connected.
            let in_pane = peer_in_pane(&stream, shared);
            match web::read_head(&stream, Instant::now() + HANDSHAKE_TIMEOUT)? {
                Incoming::Upgrade(prefix) => {
                    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
                    let stream = Prefixed::new(prefix, Stream::Unix(stream));
                    let socket = tungstenite::accept(stream)
                        .map_err(|error| anyhow::anyhow!("WebSocket upgrade: {error}"))?;
                    websocket(socket, id, shared, Session::local(in_pane))
                }
                Incoming::Plain { head, rest } if files::handles(&head) => {
                    let peer = Peer::Local { in_pane };
                    let conn = Stream::Unix(stream);
                    match shared.files.parse(&head, peer) {
                        Ok(request) => match shared.files.reserve(&request) {
                            Some(slot) => {
                                files::run(slot, conn, request, &rest, &shared.events, &|| true)?
                            }
                            None => files::refuse(conn, rest.len(), Refusal::busy())?,
                        },
                        Err(refusal) => files::refuse(conn, rest.len(), refusal)?,
                    }
                    Ok(())
                }
                Incoming::Plain { .. } | Incoming::Closed => Ok(()),
            }
        }
        _ => Ok(()), // A startup probe can connect and close without sending data.
    }
}

/// A file transfer from a TCP peer (#28). It stays unauthenticated, under the
/// pre-auth budget and deadline, until its token, scope and request check out
/// and a transfer slot is free; only then does it leave that budget.
fn serve_files(
    stream: TcpStream,
    ticket: Ticket,
    head: &[u8],
    rest: &[u8],
    shared: &Shared,
    remote: &Remote,
) -> Result<()> {
    let conn = Stream::Tcp(stream);
    let request = match shared.files.parse(head, Peer::Remote(remote)) {
        Ok(request) => request,
        Err(refusal) => return Ok(files::refuse(conn, rest.len(), refusal)?),
    };
    let Some(slot) = shared.files.reserve(&request) else {
        return Ok(files::refuse(conn, rest.len(), Refusal::busy())?);
    };
    if !ticket.release() {
        return Ok(());
    }
    let device = request.device.clone().unwrap_or_default();
    let alive = || remote.active(&device);
    Ok(files::run(
        slot,
        conn,
        request,
        rest,
        &shared.events,
        &alive,
    )?)
}

/// A port preview (#47). The capability in the path is its only credential,
/// checked by the proxy; it leaves the pre-auth budget for its own limit.
fn serve_port(
    stream: &TcpStream,
    ticket: Ticket,
    buffered: &[u8],
    shared: &Shared,
    remote: &Remote,
) -> Result<()> {
    if !ticket.release() {
        return Ok(());
    }
    let lookup = |cap: &str| super::ports::ask_actor(&shared.events, cap);
    Ok(super::ports::serve(
        stream,
        buffered,
        remote,
        &shared.ports,
        &lookup,
    )?)
}

/// Dictation (#63) from a TCP peer, under the same pre-auth rules as a file
/// transfer. The Unix socket doesn't serve it.
fn serve_dictation(
    stream: TcpStream,
    ticket: Ticket,
    head: &[u8],
    rest: &[u8],
    shared: &Shared,
    remote: &Remote,
) -> Result<()> {
    let conn = Stream::Tcp(stream);
    let request = match dictation::parse(&shared.files, head, Peer::Remote(remote)) {
        Ok(request) => request,
        Err(refusal) => return Ok(files::refuse(conn, rest.len(), refusal)?),
    };
    let admitted = match dictation::admit(&shared.files, &request) {
        Ok(admitted) => admitted,
        Err(refusal) => return Ok(files::refuse(conn, rest.len(), refusal)?),
    };
    if !ticket.release() {
        return Ok(());
    }
    let device = request.device.clone();
    let alive = || remote.active(&device);
    Ok(dictation::run(
        &shared.files,
        conn,
        request,
        admitted,
        rest,
        &alive,
    )?)
}

fn serve_tcp(
    stream: TcpStream,
    ticket: Ticket,
    id: ClientId,
    shared: &Shared,
    remote: &Remote,
) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    let head_deadline = Instant::now() + HEAD_DEADLINE;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    // Plain requests are file transfers, pairing, or fetch the web client;
    // upgrades go to the handshake, which gets the bytes read so far replayed.
    let prefix = match web::read_head(&stream, head_deadline)? {
        Incoming::Closed => return Ok(()),
        Incoming::Plain { head, rest } => {
            ticket.head_read();
            if super::ports::handles(&head) {
                return serve_port(&stream, ticket, &[head, rest].concat(), shared, remote);
            }
            if files::handles(&head) {
                return serve_files(stream, ticket, &head, &rest, shared, remote);
            }
            if dictation::handles(&head) {
                return serve_dictation(stream, ticket, &head, &rest, shared, remote);
            }
            if head.starts_with(b"POST /hook/") {
                stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
                let request = Prefixed::new([head, rest].concat(), &stream);
                let Some(hook) = remote.read_hook(request, &stream)? else {
                    return Ok(());
                };
                let status = match remote.hooks.admit(&hook) {
                    Err(status) => status,
                    Ok(permit) => {
                        let (reply, answer) = mpsc::channel();
                        if shared
                            .events
                            .try_send(ServerEvent::Webhook(hook, reply, permit))
                            .is_ok()
                        {
                            answer.recv_timeout(HANDSHAKE_TIMEOUT).unwrap_or(503)
                        } else {
                            503
                        }
                    }
                };
                let body = json!({"ok": status < 300});
                return remote::respond(&stream, status, &body);
            }
            if head.starts_with(b"P") {
                stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
                let request = Prefixed::new([head, rest].concat(), &stream);
                return remote.pair_http(request, &stream);
            }
            return Ok(web::serve(&stream, remote, &head)?);
        }
        Incoming::Upgrade(prefix) if super::ports::handles(&prefix) => {
            ticket.head_read();
            return serve_port(&stream, ticket, &prefix, shared, remote);
        }
        Incoming::Upgrade(prefix) => prefix,
    };
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let ends = (stream.local_addr()?, stream.peer_addr()?);
    let mut auth = None;
    let mut ticket = Some(ticket);
    let mut slot = None;
    let mut direct = false;
    let callback = |request: &HttpRequest, response: Response| {
        if let Some(ticket) = &ticket {
            ticket.head_read();
        }
        // A browser behind a proxy that rewrites Host to loopback (and adds
        // no X-Forwarded-*) still sends its own Origin: only a loopback one
        // (or none, a native client) counts as on this machine (#35).
        let origin_local = request
            .headers()
            .get("origin")
            .map(|origin| {
                origin
                    .to_str()
                    .ok()
                    .and_then(|o| o.strip_prefix("http://").or(o.strip_prefix("https://")))
                    .is_some_and(|host| remote.is_loopback_host(Some(host)))
            })
            .unwrap_or(true);
        direct = !request.headers().keys().any(|name| proxied(name.as_str()))
            && origin_local
            && remote.is_loopback_host(
                request
                    .headers()
                    .get("host")
                    .and_then(|host| host.to_str().ok()),
            );
        // The query string is never consulted: tokens in URLs leak into logs.
        let pairs = request
            .headers()
            .iter()
            .filter_map(|(name, value)| Some((name.as_str(), value.to_str().ok()?)));
        match Head::from_pairs(pairs).and_then(|head| remote.check_upgrade(&head)) {
            Ok(Auth::Device(device)) => match ticket
                .take()
                .ok_or("too many connections")
                .and_then(|ticket| ticket.promote(&device))
            {
                Ok(session) => {
                    slot = Some(session);
                    auth = Some(Auth::Device(device));
                    Ok(response)
                }
                Err(message) => Err(error_response(503, message)),
            },
            Ok(result) => {
                auth = Some(result);
                Ok(response)
            }
            Err(reject) => Err(error_response(
                reject.status(),
                remote::reject_message(reject),
            )),
        }
    };
    // Small limits until authenticated: the `hello` of a browser origin is read
    // before its token is checked.
    let config = WebSocketConfig::default()
        .max_message_size(Some(PRE_AUTH_MAX_MESSAGE))
        .max_frame_size(Some(PRE_AUTH_MAX_MESSAGE));
    let stream = Prefixed::new(prefix, Stream::Tcp(stream));
    let mut socket = match tungstenite::accept_hdr_with_config(stream, callback, Some(config)) {
        Ok(socket) => socket,
        Err(_) => return Ok(()),
    };
    let tcp = Some(TcpPeer {
        local: ends.0,
        peer: ends.1,
        direct,
    });
    let session = match (auth, slot, ticket) {
        (Some(Auth::Device(device)), Some(slot), _) => {
            lift_limits(&mut socket);
            Session {
                scope: device.scope,
                device: Some(device.id),
                hello_auth: None,
                slot: Some(slot),
                in_pane: false,
                tcp,
            }
        }
        (Some(Auth::Hello), _, Some(ticket)) => Session {
            scope: Scope::View,
            device: None,
            hello_auth: Some(HelloAuth { remote, ticket }),
            slot: None,
            in_pane: false,
            tcp,
        },
        _ => return Ok(()),
    };
    websocket(socket, id, shared, session)
}

/// The library's default limits, once the peer has authenticated.
fn lift_limits(socket: &mut Socket) {
    let defaults = WebSocketConfig::default();
    socket.set_config(|config| {
        config.max_message_size = defaults.max_message_size;
        config.max_frame_size = defaults.max_frame_size;
    });
}

fn error_response(status: u16, message: &str) -> ErrorResponse {
    let mut response = ErrorResponse::new(Some(format!("{message}\n")));
    *response.status_mut() = status.try_into().expect("valid status");
    let headers = response.headers_mut();
    headers.insert("content-type", "text/plain".parse().unwrap());
    headers.insert("content-length", (message.len() + 1).into());
    headers.insert("connection", "close".parse().unwrap());
    response
}

fn first_byte(stream: &UnixStream) -> io::Result<Option<u8>> {
    let mut byte = 0u8;
    // Leave the byte in the socket for the HTTP handshake or the JSON reader.
    let count = unsafe {
        libc::recv(
            stream.as_raw_fd(),
            (&raw mut byte).cast(),
            1,
            libc::MSG_PEEK,
        )
    };
    match count {
        1 => Ok(Some(byte)),
        0 => Ok(None),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_cred(stream: &UnixStream) -> Option<libc::ucred> {
    let mut creds: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // The kernel fills a ucred for the connected Unix peer.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut creds).cast(),
            &mut len,
        )
    };
    (rc == 0 && len as usize == std::mem::size_of::<libc::ucred>()).then_some(creds)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn same_user(stream: &UnixStream) -> bool {
    peer_cred(stream).is_some_and(|creds| creds.uid == ipc::uid())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn same_user(stream: &UnixStream) -> bool {
    let mut uid = 0;
    let mut gid = 0;
    // BSD and Darwin expose peer credentials as a uid and gid.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    rc == 0 && uid == ipc::uid()
}

/// Deepest process tree walked when looking for a pane ancestor.
#[cfg(target_os = "linux")]
const MAX_ANCESTORS: usize = 128;

/// Whether the peer runs inside a pane, so must not mint or revoke network
/// credentials, nor answer, start, configure, purge or search agents. Fails closed when the
/// peer or the panes cannot be read.
#[cfg(target_os = "linux")]
fn peer_in_pane(stream: &UnixStream, shared: &Shared) -> bool {
    let Some(pid) = peer_cred(stream).and_then(|creds| u32::try_from(creds.pid).ok()) else {
        return true;
    };
    let (send, reply) = mpsc::channel();
    if shared.events.send(ServerEvent::PanePids(send)).is_err() {
        return true;
    }
    match reply.recv_timeout(Duration::from_secs(10)) {
        Ok(panes) => descends_from_pane(pid, &panes, Some(std::process::id())),
        Err(_) => true,
    }
}

#[cfg(not(target_os = "linux"))]
fn peer_in_pane(_stream: &UnixStream, _shared: &Shared) -> bool {
    false
}

/// Whether `pid` runs inside one of `panes` (the processes the panes started,
/// each a session leader): it or an ancestor is one of them, or belongs to the
/// session one of them leads, which a reparented orphan keeps, or `daemon`
/// (the daemon's own pid) is a proper ancestor: perch started it. As a child
/// subreaper the daemon adopts the orphans of pane processes, so a process that
/// detaches into a new session and double forks still ends up below it (#68).
#[cfg(target_os = "linux")]
pub(super) fn descends_from_pane(pid: u32, panes: &[u32], daemon: Option<u32>) -> bool {
    if panes.is_empty() && daemon.is_none() {
        return false;
    }
    let mut current = pid;
    for _ in 0..MAX_ANCESTORS {
        let Some((_, parent, session)) = super::reaper::proc_stat(current) else {
            return true;
        };
        if panes.contains(&current) || panes.contains(&session) {
            return true;
        }
        if daemon == Some(parent) {
            return true;
        }
        if parent <= 1 {
            return false;
        }
        current = parent;
    }
    true
}

/// History is private across environments under the same uid. A daemon's
/// main thread has a kernel-visible name even when its executable was renamed
/// or upgraded on disk. Recognise older perch/amux daemons by their command
/// line, for environments that have not been restarted after upgrading.
#[cfg(target_os = "linux")]
fn peer_has_daemon_ancestor(stream: &UnixStream) -> bool {
    use std::io::Read;

    let Some(mut pid) = peer_cred(stream).and_then(|cred| u32::try_from(cred.pid).ok()) else {
        return true;
    };
    for _ in 0..MAX_ANCESTORS {
        let Some((_, parent, _)) = super::reaper::proc_stat(pid) else {
            return true;
        };
        let Ok(name) = std::fs::read(format!("/proc/{pid}/comm")) else {
            return true;
        };
        if name.strip_suffix(b"\n") == Some(super::DAEMON_COMM.to_bytes()) {
            return true;
        }
        if matches!(name.as_slice(), b"perch\n" | b"amux\n") {
            let mut command = Vec::new();
            if std::fs::File::open(format!("/proc/{pid}/cmdline"))
                .and_then(|file| file.take(8192).read_to_end(&mut command))
                .is_err()
            {
                return true;
            }
            // A truncated invocation cannot be verified.
            if command.len() == 8192 {
                return true;
            }
            let mut args = command.split(|&byte| byte == 0).skip(1);
            let mut first = args.next();
            while first == Some(b"-L") {
                args.next();
                first = args.next();
            }
            if first == Some(b"serve") {
                return true;
            }
        }
        if parent <= 1 {
            return false;
        }
        pid = parent;
    }
    true
}

#[cfg(not(target_os = "linux"))]
fn peer_has_daemon_ancestor(_stream: &UnixStream) -> bool {
    true
}

/// Headers a proxy in front of the listener adds: `tailscale serve`, a
/// reverse proxy. A request with any of them did not come straight from a
/// program on this machine.
fn proxied(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with("x-forwarded-")
        || name.starts_with("tailscale-")
        || matches!(
            name.as_str(),
            "forwarded" | "x-real-ip" | "via" | "cf-connecting-ip" | "true-client-ip"
        )
}

/// Check the actual loopback socket even when the request claims to be
/// proxied. A socket of another uid (such as the system Tailscale service)
/// is outside this daemon's panes and has no local control privileges.
#[cfg(target_os = "linux")]
fn tcp_peer_owner(tcp: &TcpPeer, shared: &Shared) -> Result<bool, &'static str> {
    let Some((uid, inode)) = super::peer::tcp_socket(tcp.peer, tcp.local) else {
        return Err(remote_access::NOT_LOCAL);
    };
    if uid != ipc::uid() {
        return Ok(false);
    }
    let pids = super::peer::socket_owners(inode);
    if pids.is_empty() {
        return Err(remote_access::NOT_LOCAL);
    }
    let (send, reply) = mpsc::channel();
    if shared.events.send(ServerEvent::PanePids(send)).is_err() {
        return Err(remote_access::IN_PANE);
    }
    let Ok(panes) = reply.recv_timeout(Duration::from_secs(10)) else {
        return Err(remote_access::IN_PANE);
    };
    let daemon = Some(std::process::id());
    match pids
        .iter()
        .any(|pid| descends_from_pane(*pid, &panes, daemon))
    {
        true => Err(remote_access::IN_PANE),
        false => Ok(true),
    }
}

#[cfg(target_os = "linux")]
fn tcp_peer_local(tcp: &TcpPeer, shared: &Shared) -> Result<(), &'static str> {
    tcp_peer_owner(tcp, shared)?
        .then_some(())
        .ok_or(remote_access::NOT_LOCAL)
}

#[cfg(not(target_os = "linux"))]
fn tcp_peer_local(_tcp: &TcpPeer, _shared: &Shared) -> Result<(), &'static str> {
    Err(remote_access::NOT_LOCAL)
}

fn legacy(mut stream: UnixStream, shared: &Shared) -> Result<()> {
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut parsed = serde_json::from_str::<Value>(&line).and_then(|value| {
        if value.get("op").is_some() {
            serde_json::from_value::<Request>(value)
        } else {
            serde_json::from_value::<NotifyMsg>(value).map(Request::Notify)
        }
    });
    if let Ok(Request::Send { in_pane, .. }) = &mut parsed {
        // Prompting an agent in Auto or Bypass needs a sender outside perch.
        *in_pane = peer_in_pane(&stream, shared);
    }
    let reply = match parsed {
        Ok(Request::HistoryExport(_)) if !cfg!(target_os = "linux") => {
            json!({"ok": false, "error": "history export needs Linux peer process verification"})
        }
        Ok(Request::HistoryExport(_))
            if peer_in_pane(&stream, shared) || peer_has_daemon_ancestor(&stream) =>
        {
            json!({"ok": false, "error": super::history::OUTSIDE_PANES})
        }
        Ok(Request::Pair { .. } | Request::Revoke { .. }) if peer_in_pane(&stream, shared) => {
            json!({
                "ok": false,
                "error": "refused inside a perch pane: an agent must not mint or revoke device \
                          credentials. Run perch pair from a shell outside perch (a program started from a \
                          pane, such as a tmux server, counts as inside)",
            })
        }
        Ok(Request::Connector { .. }) if peer_in_pane(&stream, shared) => {
            json!({
                "ok": false,
                "error": "refused inside a perch pane: an agent must not link or revoke connector \
                          clients. Run perch connector from a shell outside perch",
            })
        }
        Ok(Request::Connector { action, client }) => connector_request(shared, &action, client),
        Ok(ref req) if req.refused_in_pane() && peer_in_pane(&stream, shared) => {
            json!({"ok": false, "error": super::worktree::in_pane_error(req)})
        }
        Ok(
            req @ (Request::Pair { .. }
            | Request::Devices
            | Request::Revoke { .. }
            | Request::RemoteStatus
            | Request::RemoteSet { .. }),
        ) => {
            // Pair and revoke from a pane were refused above.
            let control = match &req {
                Request::RemoteSet { .. } | Request::RemoteStatus
                    if peer_in_pane(&stream, shared) =>
                {
                    Err(remote_access::IN_PANE)
                }
                _ => Ok(()),
            };
            remote_request(
                req,
                shared,
                &Caller {
                    control,
                    device: None,
                },
            )
        }
        Ok(req) => {
            // git for a worktree runs on a worker and may take a while.
            let wait = match super::worktree::is_async(&req) {
                true => super::worktree::ANSWER_WITHIN,
                false => Duration::from_secs(10),
            };
            let (send, reply) = mpsc::channel();
            if shared.events.send(ServerEvent::Request(req, send)).is_err() {
                return Ok(());
            }
            reply
                .recv_timeout(wait)
                .unwrap_or_else(|_| json!({"ok": false, "error": "perch did not answer"}))
        }
        Err(error) => json!({"ok": false, "error": format!("bad request: {error}")}),
    };
    writeln!(stream, "{reply}")?;
    Ok(())
}

/// `perch connector link|ls|revoke` (#39).
fn connector_request(shared: &Shared, action: &str, client: Option<String>) -> Value {
    let Some(connector) = &shared.connector else {
        return json!({
            "ok": false,
            "error": "the connector is off: set [connector] listen and public_url in config.toml \
                      and run perch serve",
        });
    };
    let result = match (action, client) {
        ("link", _) => connector.link(),
        ("ls", _) => Ok(json!({ "clients": connector.list(), "url": connector.url() })),
        ("revoke", Some(client)) => connector.revoke(&client).map(|revoked| match revoked {
            Some(id) => {
                let _ = shared
                    .events
                    .send(ServerEvent::ConnectorRevoked(id.clone()));
                json!({ "client": id })
            }
            None => json!({ "ok": false, "error": format!("no client '{client}'") }),
        }),
        _ => Err(anyhow::anyhow!("use link, ls or revoke <client>")),
    };
    match result {
        Ok(mut value) => {
            if value.get("ok").is_none() {
                value["ok"] = json!(true);
            }
            value
        }
        Err(error) => json!({"ok": false, "error": format!("{error:#}")}),
    }
}

/// Pairing, devices and remote access (#64), answered on the connection's
/// own thread: `tailscale` may take a while.
fn remote_request(req: Request, shared: &Shared, caller: &Caller) -> Value {
    let Some(access) = &shared.access else {
        return json!({"ok": false, "error": remote_access::AUTO_STARTED});
    };
    match req {
        Request::RemoteStatus => access.status(caller),
        Request::RemoteSet {
            enabled,
            method,
            public_url,
        } => access
            .set(caller, enabled, method, public_url.as_deref())
            .unwrap_or_else(|error| json!({"ok": false, "error": format!("{error:#}")})),
        req => access.devices(caller, req),
    }
}

/// The authority of one WebSocket connection.
struct Session<'a> {
    scope: Scope,
    device: Option<String>,
    /// Authenticate from the first `hello` (browser origins without credentials).
    hello_auth: Option<HelloAuth<'a>>,
    /// The TCP session budget this connection holds while it lives.
    slot: Option<SessionSlot>,
    /// A Linux peer inside a pane, or one whose socket owner could not be verified.
    in_pane: bool,
    /// A TCP peer: whether it may change remote access is found out on its
    /// first such request (#64).
    tcp: Option<TcpPeer>,
}

/// The two ends of a TCP connection, and whether its request came straight
/// to the loopback listener (no proxy headers, a loopback `Host`).
#[derive(Clone, Copy)]
struct TcpPeer {
    local: SocketAddr,
    peer: SocketAddr,
    direct: bool,
}

/// A browser connection that authenticates with its first `hello`.
struct HelloAuth<'a> {
    remote: &'a Remote,
    ticket: Ticket,
}

impl Session<'_> {
    fn local(in_pane: bool) -> Self {
        Self {
            scope: Scope::Full,
            device: None,
            hello_auth: None,
            slot: None,
            in_pane,
            tcp: None,
        }
    }

    /// Who this connection is when it asks to change remote access or pair.
    fn caller(&self, shared: &Shared) -> Caller {
        let control = if self.scope != Scope::Full {
            Err(remote_access::NOT_LOCAL)
        } else if self.in_pane {
            Err(remote_access::IN_PANE)
        } else {
            match &self.tcp {
                None => Ok(()),
                Some(tcp) if !tcp.direct => Err(remote_access::NOT_LOCAL),
                Some(tcp) => tcp_peer_local(tcp, shared),
            }
        };
        Caller {
            control,
            device: self.device.clone(),
        }
    }
}

fn websocket(
    mut socket: Socket,
    id: ClientId,
    shared: &Shared,
    mut session: Session,
) -> Result<()> {
    let hello = transport::decode_client(socket.read()?)?;
    let ClientMsg::Hello { proto, token, .. } = hello else {
        socket.send(transport::text_frame(&ServerMsg::Error {
            message: "expected a hello before attaching".into(),
        })?)?;
        return Ok(());
    };
    if let Some(HelloAuth { remote, ticket }) = session.hello_auth.take() {
        let Some(device) = token.as_deref().and_then(|token| remote.verify(token)) else {
            socket.send(transport::text_frame(&ServerMsg::Error {
                message: "401: missing or invalid device token".into(),
            })?)?;
            let _ = socket.close(Some(CloseFrame {
                code: CloseCode::Library(4401),
                reason: "missing or invalid device token".into(),
            }));
            let _ = socket.flush();
            return Ok(());
        };
        let slot = match ticket.promote(&device) {
            Ok(slot) => slot,
            Err(message) => {
                socket.send(transport::text_frame(&ServerMsg::Error {
                    message: format!("503: {message}"),
                })?)?;
                return Ok(());
            }
        };
        lift_limits(&mut socket);
        session.scope = device.scope;
        session.device = Some(device.id);
        session.slot = Some(slot);
    }
    if proto != PROTOCOL_VERSION {
        socket.send(transport::text_frame(&ServerMsg::Error {
            message: format!("daemon protocol {PROTOCOL_VERSION}, client protocol {proto}"),
        })?)?;
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if session.scope == Scope::Full
        && let Some(tcp) = &session.tcp
    {
        session.in_pane = tcp_peer_owner(tcp, shared).is_err();
    }

    stream(&socket).set_write_timeout(Some(CLIENT_TIMEOUT))?;
    let (queue, outgoing) = mpsc::sync_channel(1);
    // Keep write credits outside the actor's PTY event queue. A flood can
    // otherwise delay feedback even for a writer that drains immediately.
    let ready = Arc::new(AtomicBool::new(true));
    let client = Client::new(stream(&socket).try_clone()?, queue, Arc::clone(&ready))
        .with_device(session.device.clone())
        .with_in_pane(session.in_pane);
    let events = &shared.events;
    if events.send(ServerEvent::Attach(id, client)).is_err() {
        return Ok(());
    }
    let mut cached_caller: Option<Caller> = None;
    let result = (|| -> Result<()> {
        let mut pending_reply = None;
        let mut last_pong = Instant::now();
        let mut next_ping = last_pong + PING_INTERVAL;
        loop {
            let now = Instant::now();
            if now.duration_since(last_pong) >= CLIENT_TIMEOUT {
                return Ok(());
            }
            if now >= next_ping {
                socket.send(Message::Ping(Default::default()))?;
                next_ping = now + PING_INTERVAL;
            }

            match outgoing.recv_timeout(SOCKET_POLL) {
                Ok(packet) => {
                    socket.send(packet.frame)?;
                    for frame in packet.rest {
                        socket.send(frame)?;
                    }
                    if packet.reply == pending_reply {
                        pending_reply = None;
                    }
                    ready.store(true, Ordering::Release);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            // Read only one reply-bearing request at a time. This bounds
            // reliable replies when a connection sends but stops reading.
            if pending_reply.is_some() {
                continue;
            }
            // An empty input socket must not add a read timeout to every
            // output frame. The blocking write timeout applies to sends.
            stream(&socket).set_nonblocking(true)?;
            let frame = socket.read();
            stream(&socket).set_nonblocking(false)?;
            match frame {
                Ok(frame @ (Message::Text(_) | Message::Binary(_))) => {
                    let message = transport::decode_client(frame)?;
                    if session.scope.check(remote::access(&message)).is_err() {
                        reject_view(&mut socket, &message)?;
                        continue;
                    }
                    if let ClientMsg::Request { id: request, req } = &message
                        && matches!(
                            req,
                            Request::Pair { .. }
                                | Request::Devices
                                | Request::Revoke { .. }
                                | Request::RemoteStatus
                                | Request::RemoteSet { .. }
                        )
                    {
                        // Only a yes is kept: a refusal from a slow pane
                        // lookup must not stick to the connection.
                        let caller = match cached_caller.take() {
                            Some(caller) => caller,
                            None => session.caller(shared),
                        };
                        let reply = remote_request(req.clone(), shared, &caller);
                        if caller.control.is_ok() {
                            cached_caller = Some(caller);
                        }
                        socket.send(transport::text_frame(&ServerMsg::Reply {
                            id: *request,
                            result: Ok(reply),
                        })?)?;
                        continue;
                    }
                    pending_reply = match &message {
                        ClientMsg::Cmd { id, .. } | ClientMsg::Request { id, .. } => Some(*id),
                        _ => None,
                    };
                    if events.send(ServerEvent::Client(id, message)).is_err() {
                        return Ok(());
                    }
                }
                Ok(Message::Pong(_)) => last_pong = Instant::now(),
                Ok(Message::Ping(_)) => socket.flush()?,
                Ok(Message::Close(_)) => {
                    let _ = socket.flush();
                    return Ok(());
                }
                Ok(_) => {}
                Err(Error::Io(error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
    })();
    let _ = events.send(ServerEvent::Detach(id));
    result
}

/// Tell a view-only client its message was dropped. Focus and ring acks are
/// sent implicitly by every TUI, so they are dropped silently.
fn reject_view(socket: &mut Socket, message: &ClientMsg) -> Result<()> {
    const DENIED: &str = "view-only device: input and control are not allowed";
    let reply = match message {
        ClientMsg::Focus { .. } | ClientMsg::AckRing { .. } | ClientMsg::WatcherSubscribe => {
            return Ok(());
        }
        ClientMsg::Cmd { id, .. } | ClientMsg::Request { id, .. } => ServerMsg::Reply {
            id: *id,
            result: Err(DENIED.into()),
        },
        _ => ServerMsg::Error {
            message: DENIED.into(),
        },
    };
    socket.send(transport::text_frame(&reply)?)?;
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn profile_tcp_caller_checks_use_the_socket_for_proxied_hosts_too() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, peer) = listener.accept().unwrap();
        let tcp = TcpPeer {
            local: server.local_addr().unwrap(),
            peer,
            direct: false,
        };
        let (events, rx) = mpsc::sync_channel(2);
        let shared = Shared {
            events,
            ids: Arc::default(),
            access: None,
            connector: None,
            files: Arc::new(Files::new(&crate::config::ServerConfig::default())),
            ports: Arc::default(),
        };
        let actor = thread::spawn(move || {
            for panes in [Vec::new(), vec![std::process::id()]] {
                let ServerEvent::PanePids(reply) = rx.recv().unwrap() else {
                    panic!("expected pane lookup");
                };
                reply.send(panes).unwrap();
            }
        });
        assert_eq!(tcp_peer_owner(&tcp, &shared), Ok(true));
        assert_eq!(tcp_peer_owner(&tcp, &shared), Err(remote_access::IN_PANE));
        actor.join().unwrap();
        let unverified = TcpPeer {
            peer: "127.0.0.1:0".parse().unwrap(),
            ..tcp
        };
        assert_eq!(
            tcp_peer_owner(&unverified, &shared),
            Err(remote_access::NOT_LOCAL)
        );
    }
}

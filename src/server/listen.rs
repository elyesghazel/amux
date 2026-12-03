//! The local socket (WebSocket attachments and legacy line-JSON requests) and
//! the optional loopback TCP listener for paired devices.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tungstenite::handshake::server::{ErrorResponse, Request as HttpRequest, Response};
use tungstenite::protocol::CloseFrame;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Error, Message, WebSocket};

use crate::auth::Scope;
use crate::ipc;
use crate::proto::{ClientMsg, NotifyMsg, PROTOCOL_VERSION, Request, ServerMsg};
use crate::transport::{self, HANDSHAKE_TIMEOUT, Stream};

use super::client::{CLIENT_TIMEOUT, Client};
use super::remote::{self, Auth, Head, Remote};
use super::{ClientId, ServerEvent};

const SOCKET_POLL: Duration = Duration::from_millis(2);
const PING_INTERVAL: Duration = Duration::from_secs(10);
/// Concurrent TCP connections, including handshakes and pairing requests.
const MAX_TCP_CONNECTIONS: usize = 32;

/// What every connection handler needs.
#[derive(Clone)]
pub struct Shared {
    pub events: SyncSender<ServerEvent>,
    pub ids: Arc<AtomicU64>,
    pub remote: Option<Arc<Remote>>,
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
        for worker in workers {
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

/// Serve paired devices on an already bound loopback listener.
pub fn listen_tcp(listener: TcpListener, shared: Shared, remote: Arc<Remote>) -> Result<Listener> {
    listener.set_nonblocking(true)?;
    let (stop, shutdown) = mpsc::channel();
    let thread = accept_loop(
        move || {
            listener
                .accept()
                .map(|(stream, peer)| peer.ip().is_loopback().then_some(stream))
        },
        move |stream| {
            let id = shared.next_id();
            let _ = serve_tcp(stream, id, &shared, &remote);
        },
        MAX_TCP_CONNECTIONS,
        shutdown,
    );
    Ok(Listener {
        path: None,
        stop: Some(stop),
        thread: Some(thread),
    })
}

fn serve_connection(stream: UnixStream, id: ClientId, shared: &Shared) -> Result<()> {
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    match first_byte(&stream)? {
        Some(b'{') => legacy(stream, shared),
        Some(b'G') => {
            let socket = tungstenite::accept(Stream::Unix(stream))
                .map_err(|error| anyhow::anyhow!("WebSocket upgrade: {error}"))?;
            websocket(socket, id, shared, Session::local())
        }
        _ => Ok(()), // A startup probe can connect and close without sending data.
    }
}

fn serve_tcp(stream: TcpStream, id: ClientId, shared: &Shared, remote: &Remote) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut byte = [0u8; 1];
    if stream.peek(&mut byte)? == 0 {
        return Ok(());
    }
    if byte[0] == b'P' {
        return remote.pair_http(&stream);
    }
    let mut auth = None;
    let callback = |request: &HttpRequest, response: Response| {
        // The query string is never consulted: tokens in URLs leak into logs.
        let pairs = request
            .headers()
            .iter()
            .filter_map(|(name, value)| Some((name.as_str(), value.to_str().ok()?)));
        match Head::from_pairs(pairs).and_then(|head| remote.check_upgrade(&head)) {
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
    let socket = match tungstenite::accept_hdr(Stream::Tcp(stream), callback) {
        Ok(socket) => socket,
        Err(_) => return Ok(()),
    };
    let session = match auth {
        Some(Auth::Device(device)) => Session {
            scope: device.scope,
            device: Some(device.id),
            hello_auth: None,
        },
        Some(Auth::Hello) => Session {
            scope: Scope::View,
            device: None,
            hello_auth: Some(remote),
        },
        None => return Ok(()),
    };
    websocket(socket, id, shared, session)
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
fn same_user(stream: &UnixStream) -> bool {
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
    rc == 0 && len as usize == std::mem::size_of::<libc::ucred>() && creds.uid == ipc::uid()
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn same_user(stream: &UnixStream) -> bool {
    let mut uid = 0;
    let mut gid = 0;
    // BSD and Darwin expose peer credentials as a uid and gid.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    rc == 0 && uid == ipc::uid()
}

fn legacy(mut stream: UnixStream, shared: &Shared) -> Result<()> {
    let mut line = String::new();
    if BufReader::new(&stream).read_line(&mut line)? == 0 {
        return Ok(());
    }
    let parsed = serde_json::from_str::<Value>(&line).and_then(|value| {
        if value.get("op").is_some() {
            serde_json::from_value::<Request>(value)
        } else {
            serde_json::from_value::<NotifyMsg>(value).map(Request::Notify)
        }
    });
    let reply = match parsed {
        Ok(req @ (Request::Pair { .. } | Request::Devices | Request::Revoke { .. })) => {
            devices_request(req, shared)
        }
        Ok(req) => {
            let (send, reply) = mpsc::channel();
            if shared.events.send(ServerEvent::Request(req, send)).is_err() {
                return Ok(());
            }
            reply
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|_| json!({"ok": false, "error": "perch did not answer"}))
        }
        Err(error) => json!({"ok": false, "error": format!("bad request: {error}")}),
    };
    writeln!(stream, "{reply}")?;
    Ok(())
}

/// Pairing and device management, only on the same-user local socket.
fn devices_request(req: Request, shared: &Shared) -> Value {
    let Some(remote) = &shared.remote else {
        return json!({
            "ok": false,
            "error": "this daemon has no TCP listener: set [server] listen = \"127.0.0.1:7878\" \
                      and run `perch serve`",
        });
    };
    let result = match req {
        Request::Pair { label, scope } => remote.issue(scope, label),
        Request::Devices => Ok(remote.list()),
        Request::Revoke { device } => remote.revoke(&device).map(|revoked| match revoked {
            Some(id) => {
                let _ = shared.events.send(ServerEvent::Revoked(id.clone()));
                json!({"ok": true, "device": id})
            }
            None => json!({"ok": false, "error": format!("no device '{device}'")}),
        }),
        _ => unreachable!("only device requests"),
    };
    result.unwrap_or_else(|error| json!({"ok": false, "error": format!("{error:#}")}))
}

/// The authority of one WebSocket connection.
struct Session<'a> {
    scope: Scope,
    device: Option<String>,
    /// Authenticate from the first `hello` (browser origins without credentials).
    hello_auth: Option<&'a Remote>,
}

impl Session<'_> {
    fn local() -> Self {
        Self {
            scope: Scope::Full,
            device: None,
            hello_auth: None,
        }
    }
}

fn websocket(
    mut socket: WebSocket<Stream>,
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
    if let Some(remote) = session.hello_auth {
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
        session.scope = device.scope;
        session.device = Some(device.id);
    }
    if proto != PROTOCOL_VERSION {
        socket.send(transport::text_frame(&ServerMsg::Error {
            message: format!("daemon protocol {PROTOCOL_VERSION}, client protocol {proto}"),
        })?)?;
        return Ok(());
    }

    socket.get_ref().set_write_timeout(Some(CLIENT_TIMEOUT))?;
    let (queue, outgoing) = mpsc::sync_channel(1);
    // Keep write credits outside the actor's PTY event queue. A flood can
    // otherwise delay feedback even for a writer that drains immediately.
    let ready = Arc::new(AtomicBool::new(true));
    let client = Client::new(socket.get_ref().try_clone()?, queue, Arc::clone(&ready))
        .with_device(session.device.clone());
    let events = &shared.events;
    if events.send(ServerEvent::Attach(id, client)).is_err() {
        return Ok(());
    }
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
                    if let Some(body) = packet.body {
                        socket.send(body)?;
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
            socket.get_ref().set_nonblocking(true)?;
            let frame = socket.read();
            socket.get_ref().set_nonblocking(false)?;
            match frame {
                Ok(frame @ (Message::Text(_) | Message::Binary(_))) => {
                    let message = transport::decode_client(frame)?;
                    if session.scope.check(remote::access(&message)).is_err() {
                        reject_view(&mut socket, &message)?;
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
fn reject_view(socket: &mut WebSocket<Stream>, message: &ClientMsg) -> Result<()> {
    const DENIED: &str = "view-only device: input and control are not allowed";
    let reply = match message {
        ClientMsg::Focus { .. } | ClientMsg::AckRing { .. } => return Ok(()),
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

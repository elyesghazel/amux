//! One local socket for WebSocket attachments and legacy line-JSON requests.

use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tungstenite::{Error, Message};

use crate::ipc;
use crate::proto::{ClientMsg, NotifyMsg, PROTOCOL_VERSION, Request, ServerMsg};
use crate::transport::{self, HANDSHAKE_TIMEOUT};

use super::client::{CLIENT_TIMEOUT, Client};
use super::{ClientId, ServerEvent};

const SOCKET_POLL: Duration = Duration::from_millis(2);
const PING_INTERVAL: Duration = Duration::from_secs(10);

pub struct Listener {
    path: Option<PathBuf>,
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Listener {
    pub fn stop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = self.stop.send(());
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

/// The daemon holds its lifetime lock through bind, service and unlink.
pub fn listen(path: &Path, events: SyncSender<ServerEvent>) -> Result<Listener> {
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
    let thread = thread::spawn(move || {
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        let mut next_client = 1;
        loop {
            workers.retain(|worker| !worker.is_finished());
            if shutdown.try_recv().is_ok() {
                break;
            }
            match listener.accept() {
                Ok((stream, _)) if same_user(&stream) => {
                    let events = events.clone();
                    let id = next_client;
                    next_client += 1;
                    workers.push(thread::spawn(move || {
                        let _ = serve_connection(stream, id, &events);
                    }));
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
        drop(listener);
        // Deliver replies to outstanding legacy requests, including kill-server.
        // The actor closes WebSockets and drops pending request senders on exit.
        for worker in workers {
            let _ = worker.join();
        }
    });
    Ok(Listener {
        path: Some(path.to_path_buf()),
        stop,
        thread: Some(thread),
    })
}

fn serve_connection(
    stream: UnixStream,
    id: ClientId,
    events: &SyncSender<ServerEvent>,
) -> Result<()> {
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    match first_byte(&stream)? {
        Some(b'{') => legacy(stream, events),
        Some(b'G') => websocket(stream, id, events),
        _ => Ok(()), // A startup probe can connect and close without sending data.
    }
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

fn legacy(mut stream: UnixStream, events: &SyncSender<ServerEvent>) -> Result<()> {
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
        Ok(req) => {
            let (send, reply) = mpsc::channel();
            if events.send(ServerEvent::Request(req, send)).is_err() {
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

fn websocket(stream: UnixStream, id: ClientId, events: &SyncSender<ServerEvent>) -> Result<()> {
    let mut socket = tungstenite::accept(stream)
        .map_err(|error| anyhow::anyhow!("WebSocket upgrade: {error}"))?;
    let hello = transport::decode_client(socket.read()?)?;
    let ClientMsg::Hello { proto, .. } = hello else {
        socket.send(transport::text_frame(&ServerMsg::Error {
            message: "expected a hello before attaching".into(),
        })?)?;
        return Ok(());
    };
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
    let client = Client::new(socket.get_ref().try_clone()?, queue, Arc::clone(&ready));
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

//! WebSocket framing shared by the listeners and the TUI.

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::{Error, Message, WebSocket};

use crate::event::AppEvent;
use crate::layout::PaneId;
use crate::proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg};

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
const READ_INTERVAL: Duration = Duration::from_millis(8);
const HEADER_LEN: usize = 13;
const OUTPUT: u8 = 0;
const SNAPSHOT: u8 = 1;
const INPUT: u8 = 2;

pub fn text_frame(message: &impl Serialize) -> Result<Message> {
    Ok(Message::Text(serde_json::to_string(message)?.into()))
}

fn binary_frame(kind: u8, pane: PaneId, offset: u64, bytes: &[u8]) -> Message {
    let mut frame = Vec::with_capacity(HEADER_LEN + bytes.len());
    frame.push(kind);
    frame.extend_from_slice(&pane.to_be_bytes());
    frame.extend_from_slice(&offset.to_be_bytes());
    frame.extend_from_slice(bytes);
    Message::Binary(frame.into())
}

fn binary_parts(frame: &[u8]) -> Result<(u8, PaneId, u64, Vec<u8>)> {
    ensure!(frame.len() >= HEADER_LEN, "short perch binary header");
    let pane = PaneId::from_be_bytes(frame[1..5].try_into().unwrap());
    let offset = u64::from_be_bytes(frame[5..HEADER_LEN].try_into().unwrap());
    Ok((frame[0], pane, offset, frame[HEADER_LEN..].to_vec()))
}

pub fn encode_client(message: &ClientMsg) -> Result<Message> {
    match message {
        ClientMsg::Input { pane, bytes } => Ok(binary_frame(INPUT, *pane, 0, bytes)),
        _ => text_frame(message),
    }
}

pub fn decode_client(message: Message) -> Result<ClientMsg> {
    match message {
        Message::Text(json) => Ok(serde_json::from_str(json.as_str())?),
        Message::Binary(frame) => match binary_parts(&frame)? {
            (INPUT, pane, _, bytes) => Ok(ClientMsg::Input { pane, bytes }),
            (kind, ..) => bail!("unexpected client binary kind {kind}"),
        },
        _ => bail!("unexpected client message"),
    }
}

pub fn encode_server(message: &ServerMsg) -> Result<Message> {
    match message {
        ServerMsg::Output {
            pane,
            offset,
            bytes,
        } => Ok(binary_frame(OUTPUT, *pane, *offset, bytes)),
        ServerMsg::Snapshot {
            pane,
            offset,
            bytes,
        } => Ok(binary_frame(SNAPSHOT, *pane, *offset, bytes)),
        _ => text_frame(message),
    }
}

pub fn decode_server(message: Message) -> Result<ServerMsg> {
    match message {
        Message::Text(json) => Ok(serde_json::from_str(json.as_str())?),
        Message::Binary(frame) => match binary_parts(&frame)? {
            (OUTPUT, pane, offset, bytes) => Ok(ServerMsg::Output {
                pane,
                offset,
                bytes,
            }),
            (SNAPSHOT, pane, offset, bytes) => Ok(ServerMsg::Snapshot {
                pane,
                offset,
                bytes,
            }),
            (kind, ..) => bail!("unexpected server binary kind {kind}"),
        },
        _ => bail!("unexpected server message"),
    }
}

/// A connected daemon socket: the local Unix socket or a loopback TCP connection.
pub enum Stream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Stream {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(match self {
            Self::Unix(stream) => Self::Unix(stream.try_clone()?),
            Self::Tcp(stream) => Self::Tcp(stream.try_clone()?),
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.set_read_timeout(timeout),
            Self::Tcp(stream) => stream.set_read_timeout(timeout),
        }
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.set_write_timeout(timeout),
            Self::Tcp(stream) => stream.set_write_timeout(timeout),
        }
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.set_nonblocking(nonblocking),
            Self::Tcp(stream) => stream.set_nonblocking(nonblocking),
        }
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.shutdown(how),
            Self::Tcp(stream) => stream.shutdown(how),
        }
    }
}

impl From<UnixStream> for Stream {
    fn from(stream: UnixStream) -> Self {
        Self::Unix(stream)
    }
}

impl From<TcpStream> for Stream {
    fn from(stream: TcpStream) -> Self {
        Self::Tcp(stream)
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.read(buf),
            Self::Tcp(stream) => stream.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Unix(stream) => stream.write(buf),
            Self::Tcp(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.flush(),
            Self::Tcp(stream) => stream.flush(),
        }
    }
}

/// Where a client attaches: the environment's socket, or a paired daemon over TCP.
#[derive(Clone)]
pub enum Endpoint {
    Local {
        env: String,
        path: PathBuf,
    },
    Remote {
        /// `host:port` of the loopback listener.
        authority: String,
        /// Sent as `Authorization: Bearer`, never in the URL.
        token: String,
    },
}

impl Endpoint {
    pub fn local(env: &str, path: PathBuf) -> Self {
        Self::Local {
            env: env.to_owned(),
            path,
        }
    }

    pub fn connect(&self) -> io::Result<Stream> {
        match self {
            Self::Local { path, .. } => UnixStream::connect(path).map(Stream::Unix),
            Self::Remote { authority, .. } => {
                let stream = TcpStream::connect(authority.as_str())?;
                stream.set_nodelay(true)?;
                Ok(Stream::Tcp(stream))
            }
        }
    }

    fn request(&self) -> Result<tungstenite::handshake::client::Request> {
        match self {
            Self::Local { .. } => Ok("ws://localhost/".into_client_request()?),
            Self::Remote { authority, token } => {
                let mut request = format!("ws://{authority}/").into_client_request()?;
                let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
                value.set_sensitive(true);
                request.headers_mut().insert("authorization", value);
                Ok(request)
            }
        }
    }
}

pub fn open_client(
    stream: impl Into<Stream>,
    endpoint: &Endpoint,
) -> Result<(WebSocket<Stream>, String)> {
    let stream = stream.into();
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let (mut socket, _) = tungstenite::client(endpoint.request()?, stream)
        .map_err(|error| anyhow::anyhow!("WebSocket upgrade: {error}"))?;
    socket.send(encode_client(&ClientMsg::Hello {
        proto: PROTOCOL_VERSION,
        kind: "tui".into(),
        name: "perch".into(),
        token: None,
    })?)?;
    match decode_server(socket.read().context("waiting for daemon welcome")?)? {
        ServerMsg::Welcome {
            proto,
            env: actual,
            instance,
            ..
        } => {
            ensure!(
                proto == PROTOCOL_VERSION,
                "daemon protocol {proto}, client protocol {PROTOCOL_VERSION}"
            );
            if let Endpoint::Local { env, .. } = endpoint {
                ensure!(
                    *env == actual,
                    "connected to environment '{actual}', expected '{env}'"
                );
            }
            Ok((socket, instance))
        }
        ServerMsg::Error { message } => bail!("{message}"),
        _ => bail!("expected a welcome from the daemon"),
    }
}

pub fn attach(
    stream: Stream,
    endpoint: Endpoint,
) -> Result<(impl Fn(ClientMsg) + use<>, Receiver<AppEvent>)> {
    let (mut socket, mut instance) = open_client(stream, &endpoint)?;
    let (send, mut outgoing) = mpsc::channel();
    let active = Arc::new(Mutex::new(Some(send)));
    let client = Arc::downgrade(&active);
    let (incoming, messages) = mpsc::sync_channel(64);
    std::thread::spawn(move || {
        loop {
            let _ = pump(socket, outgoing, |frame| {
                Ok(incoming
                    .send(AppEvent::Server(decode_server(frame)?))
                    .is_ok())
            });
            if let Some(client) = client.upgrade() {
                *client.lock().unwrap() = None;
            } else {
                return;
            }
            if incoming.send(AppEvent::ServerReconnecting).is_err() {
                return;
            }
            // Reattach to the running daemon, without auto-starting a new one
            // if it deliberately shut down (e.g. after the last pane closed).
            let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
            loop {
                if let Ok(stream) = endpoint.connect()
                    && let Ok((next, next_instance)) = open_client(stream, &endpoint)
                {
                    let same_daemon = instance == next_instance;
                    instance = next_instance;
                    socket = next;
                    let (send, receive) = mpsc::channel();
                    outgoing = receive;
                    let Some(client) = client.upgrade() else {
                        return;
                    };
                    *client.lock().unwrap() = Some(send);
                    if incoming
                        .send(AppEvent::ServerReconnected { same_daemon })
                        .is_err()
                    {
                        return;
                    }
                    break;
                }
                if Instant::now() >= deadline {
                    let _ = incoming.send(AppEvent::ServerDisconnected);
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    });
    Ok((
        move |message| {
            if let Some(send) = active.lock().unwrap().as_ref() {
                let _ = send.send(message);
            }
        },
        messages,
    ))
}

// One thread owns both halves of the WebSocket, including its control frames.
// Give reads a chance between write batches, even during heavy PTY output.
fn pump(
    mut socket: WebSocket<Stream>,
    outgoing: Receiver<ClientMsg>,
    mut receive: impl FnMut(Message) -> Result<bool>,
) -> Result<()> {
    socket.get_mut().set_read_timeout(Some(READ_INTERVAL))?;
    loop {
        for _ in 0..32 {
            match outgoing.try_recv() {
                Ok(message) => socket.send(encode_client(&message)?)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        match socket.read() {
            Ok(frame @ (Message::Text(_) | Message::Binary(_))) => {
                if !receive(frame)? {
                    return Ok(());
                }
            }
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
}

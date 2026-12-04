//! WebSocket framing shared by the listeners and the TUI.

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv6Addr, Shutdown, TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use serde::Serialize;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::{Error, Message, WebSocket};

use crate::event::AppEvent;
use crate::layout::PaneId;
use crate::proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg};

pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// A remote link that delivers nothing for this long (not even the daemon's
/// 10s pings) is treated as dropped, e.g. a half-open TCP connection.
const LINK_IDLE: Duration = Duration::from_secs(15);
/// Reconnect backoff for TLS remote environments, which retry until the
/// daemon answers again or rejects the device.
const BACKOFF_MIN: Duration = Duration::from_millis(250);
const BACKOFF_MAX: Duration = Duration::from_secs(5);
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
        Message::Text(json) => decode_server_text(json.as_str()),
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

/// `agent_events` carries raw JSON events, which serde cannot read back
/// through the internally tagged `ServerMsg`: decode that one by hand.
fn decode_server_text(json: &str) -> Result<ServerMsg> {
    #[derive(serde::Deserialize)]
    struct Events {
        t: String,
        pane: crate::layout::PaneId,
        agent: String,
        #[serde(default)]
        reset: bool,
        events: Vec<Box<serde_json::value::RawValue>>,
    }
    match serde_json::from_str::<ServerMsg>(json) {
        Ok(msg) => Ok(msg),
        Err(error) => match serde_json::from_str::<Events>(json) {
            Ok(e) if e.t == "agent_events" => Ok(ServerMsg::AgentEvents {
                pane: e.pane,
                agent: e.agent,
                reset: e.reset,
                events: e.events,
            }),
            _ => Err(error.into()),
        },
    }
}

type TlsStream = StreamOwned<ClientConnection, TcpStream>;

/// A connected daemon socket: the local Unix socket, a loopback TCP
/// connection, or TLS to a remote daemon (e.g. behind `tailscale serve`).
pub enum Stream {
    Unix(UnixStream),
    Tcp(TcpStream),
    Tls(Box<TlsStream>),
}

impl Stream {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(match self {
            Self::Unix(stream) => Self::Unix(stream.try_clone()?),
            Self::Tcp(stream) => Self::Tcp(stream.try_clone()?),
            Self::Tls(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "a TLS stream cannot be cloned",
                ));
            }
        })
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.set_read_timeout(timeout),
            Self::Tcp(stream) => stream.set_read_timeout(timeout),
            Self::Tls(stream) => stream.get_ref().set_read_timeout(timeout),
        }
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.set_write_timeout(timeout),
            Self::Tcp(stream) => stream.set_write_timeout(timeout),
            Self::Tls(stream) => stream.get_ref().set_write_timeout(timeout),
        }
    }

    pub fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.set_nonblocking(nonblocking),
            Self::Tcp(stream) => stream.set_nonblocking(nonblocking),
            Self::Tls(stream) => stream.get_ref().set_nonblocking(nonblocking),
        }
    }

    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Unix(stream) => stream.shutdown(how),
            Self::Tcp(stream) => stream.shutdown(how),
            Self::Tls(stream) => stream.get_ref().shutdown(how),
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

/// Retry `op` while a signal interrupts it. A socket with a read or write
/// timeout fails with EINTR on any handled signal (SA_RESTART doesn't apply),
/// and tungstenite gives up on the first error.
fn retry<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match op() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        retry(|| match self {
            Self::Unix(stream) => stream.read(buf),
            Self::Tcp(stream) => stream.read(buf),
            Self::Tls(stream) => stream.read(buf),
        })
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        retry(|| match self {
            Self::Unix(stream) => stream.write(buf),
            Self::Tcp(stream) => stream.write(buf),
            Self::Tls(stream) => stream.write(buf),
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        retry(|| match self {
            Self::Unix(stream) => stream.flush(),
            Self::Tcp(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        })
    }
}

/// The rustls client config: webpki roots, verification always on.
pub(crate) fn tls_config() -> Arc<ClientConfig> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            Arc::new(
                ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .expect("ring supports the default TLS versions")
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone()
}

/// A paired daemon's URL. `https://` / `wss://` reach it through TLS (e.g.
/// `tailscale serve`); plain `http://` / `ws://` is allowed for loopback
/// hosts only, so a device token never crosses a network in the clear.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteUrl {
    tls: bool,
    /// Lowercase host as written in the URL, IPv6 in brackets.
    host: String,
    port: u16,
    /// Lets integration tests drive a plain loopback link through the TLS
    /// reconnect loop, since they cannot serve a trusted certificate.
    #[cfg(test)]
    retry_plain: bool,
}

impl RemoteUrl {
    pub fn parse(url: &str) -> Result<Self> {
        let url = url.trim();
        let usage = || {
            format!(
                "'{url}': use https://HOST[:PORT] (e.g. tailscale serve) or http://127.0.0.1:PORT"
            )
        };
        let (scheme, rest) = url.split_once("://").with_context(usage)?;
        let tls = match scheme.to_ascii_lowercase().as_str() {
            "https" | "wss" => true,
            "http" | "ws" => false,
            _ => bail!(usage()),
        };
        let authority = rest.split('/').next().unwrap_or_default();
        ensure!(
            !authority.is_empty() && !authority.contains(['?', '#', '@']),
            "'{url}' has no host[:port]"
        );
        let (host, port) = match authority.strip_prefix('[') {
            Some(bracketed) => {
                let (ip, tail) = bracketed
                    .split_once(']')
                    .with_context(|| format!("'{url}': unclosed IPv6 bracket"))?;
                ip.parse::<Ipv6Addr>()
                    .with_context(|| format!("'{url}': bad IPv6 address"))?;
                let port = match tail {
                    "" => None,
                    tail => Some(tail.strip_prefix(':').with_context(usage)?),
                };
                (format!("[{ip}]"), port)
            }
            None => match authority.split_once(':') {
                Some((host, port)) => (host.to_owned(), Some(port)),
                None => (authority.to_owned(), None),
            },
        };
        ensure!(!host.is_empty(), "'{url}' has no host");
        let port = match port {
            Some(port) => port
                .parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .with_context(|| format!("'{url}': bad port '{port}'"))?,
            None if tls => 443,
            None => 80,
        };
        let parsed = Self {
            tls,
            host: host.to_ascii_lowercase(),
            port,
            #[cfg(test)]
            retry_plain: false,
        };
        ensure!(
            parsed.tls || parsed.loopback(),
            "refusing to send a device token over plain {scheme}:// to {host}: without TLS \
             only 127.0.0.1, ::1 and localhost are allowed; use https://{host} (e.g. behind \
             tailscale serve)"
        );
        Ok(parsed)
    }

    fn default_port(&self) -> u16 {
        if self.tls { 443 } else { 80 }
    }

    /// `host[:port]`, the port left out when it is the scheme's default: the
    /// `Host` header.
    pub fn authority(&self) -> String {
        if self.port == self.default_port() {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// The host without IPv6 brackets, for DNS, SNI and certificate checks.
    fn bare_host(&self) -> &str {
        self.host.trim_start_matches('[').trim_end_matches(']')
    }

    fn loopback(&self) -> bool {
        self.host == "localhost"
            || self
                .bare_host()
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    }

    /// The WebSocket URL: `https` maps to `wss`, `http` to `ws`.
    pub fn ws_url(&self) -> String {
        format!("{}/", self.token_key())
    }

    /// The key the device token is saved under: `wss://host[:port]` or
    /// `ws://host[:port]`. The scheme is part of it, so a token paired over
    /// TLS is never sent over a plain loopback port of the same host:port.
    pub fn token_key(&self) -> String {
        let scheme = if self.tls { "wss" } else { "ws" };
        format!("{scheme}://{}", self.authority())
    }

    /// How a dropped link to this daemon is re-established. Only TLS proves
    /// the daemon's identity: whoever binds a freed loopback port would get
    /// the Bearer token, so a plain link is retried once, not in a loop.
    fn reconnect(&self) -> Reconnect {
        #[cfg(test)]
        if self.retry_plain {
            return Reconnect::Backoff;
        }
        if self.tls {
            Reconnect::Backoff
        } else {
            Reconnect::Once
        }
    }

    /// Test-only: reconnect a plain loopback link like a TLS one.
    #[cfg(test)]
    pub fn retrying_plain_for_tests(mut self) -> Self {
        self.retry_plain = true;
        self
    }

    /// Connect with a bounded timeout, so a dead network cannot hang a
    /// reconnect for the kernel's minutes-long SYN retries. With TLS, a
    /// verified handshake completes before this returns.
    pub fn connect(&self) -> io::Result<Stream> {
        let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
        let mut connected = None;
        for addr in (self.bare_host(), self.port).to_socket_addrs()? {
            // A plain link never leaves the machine, even if `localhost`
            // resolves somewhere else.
            if !self.tls && !addr.ip().is_loopback() {
                last = io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("{} resolved to non-loopback {addr} without TLS", self.host),
                );
                continue;
            }
            match TcpStream::connect_timeout(&addr, HANDSHAKE_TIMEOUT) {
                Ok(stream) => {
                    connected = Some(stream);
                    break;
                }
                Err(error) => last = error,
            }
        }
        let mut stream = connected.ok_or(last)?;
        stream.set_nodelay(true)?;
        if !self.tls {
            return Ok(Stream::Tcp(stream));
        }
        let name = ServerName::try_from(self.bare_host().to_owned())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let mut conn = ClientConnection::new(tls_config(), name).map_err(io::Error::other)?;
        stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
        stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
        while conn.is_handshaking() {
            conn.complete_io(&mut stream).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("TLS handshake with {}: {error}", self.host),
                )
            })?;
        }
        Ok(Stream::Tls(Box::new(StreamOwned::new(conn, stream))))
    }
}

impl std::fmt::Display for RemoteUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let scheme = if self.tls { "https" } else { "http" };
        write!(f, "{scheme}://{}", self.authority())
    }
}

/// How the TUI re-establishes a dropped link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reconnect {
    /// The local socket: retry briefly while the daemon restarts, then quit.
    Window,
    /// Plain loopback TCP: the one immediate attempt only. The server cannot
    /// be authenticated, so the token is not offered to the port repeatedly.
    Once,
    /// TLS: back off until the daemon answers or rejects the device.
    Backoff,
}

impl Reconnect {
    /// The wait before another attempt after `failures` failed ones (at least
    /// one) over `elapsed`, or `None` to give up.
    fn retry_after(self, failures: u32, elapsed: Duration) -> Option<Duration> {
        match self {
            Self::Window => (elapsed < HANDSHAKE_TIMEOUT).then_some(Duration::from_millis(100)),
            Self::Once => None,
            Self::Backoff => {
                let doublings = failures.saturating_sub(1).min(16);
                Some((BACKOFF_MIN * 2u32.pow(doublings)).min(BACKOFF_MAX))
            }
        }
    }
}

/// Where a client attaches: the environment's socket, or a paired daemon over
/// loopback TCP or TLS.
#[derive(Clone)]
pub enum Endpoint {
    Local {
        env: String,
        path: PathBuf,
    },
    Remote {
        url: RemoteUrl,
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
            Self::Remote { url, .. } => url.connect(),
        }
    }

    fn remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }

    fn reconnect(&self) -> Reconnect {
        match self {
            Self::Local { .. } => Reconnect::Window,
            Self::Remote { url, .. } => url.reconnect(),
        }
    }

    fn request(&self) -> Result<tungstenite::handshake::client::Request> {
        match self {
            Self::Local { .. } => Ok("ws://localhost/".into_client_request()?),
            Self::Remote { url, token } => {
                let mut request = url.ws_url().into_client_request()?;
                let mut value = HeaderValue::from_str(&format!("Bearer {token}"))?;
                value.set_sensitive(true);
                request.headers_mut().insert("authorization", value);
                Ok(request)
            }
        }
    }
}

/// The daemon answered but refused this client (revoked token, bad origin,
/// protocol or environment mismatch). Retrying cannot help.
#[derive(Debug)]
pub struct Rejected(pub String);

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Rejected {}

#[cfg(test)]
pub fn open_client(
    stream: impl Into<Stream>,
    endpoint: &Endpoint,
) -> Result<(WebSocket<Stream>, String)> {
    open_welcomed(stream, endpoint).map(|(socket, instance, _)| (socket, instance))
}

/// `open_client`, keeping the daemon's welcome for the client that shows it.
fn open_welcomed(
    stream: impl Into<Stream>,
    endpoint: &Endpoint,
) -> Result<(WebSocket<Stream>, String, ServerMsg)> {
    let stream = stream.into();
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let (mut socket, _) =
        tungstenite::client(endpoint.request()?, stream).map_err(|error| match error {
            tungstenite::HandshakeError::Failure(Error::Http(response))
                if response.status().is_client_error() =>
            {
                anyhow::Error::new(Rejected(format!(
                    "daemon refused the connection: {}",
                    response.status()
                )))
            }
            error => anyhow::anyhow!("WebSocket upgrade: {error}"),
        })?;
    socket.send(encode_client(&ClientMsg::Hello {
        proto: PROTOCOL_VERSION,
        kind: "tui".into(),
        name: "perch".into(),
        token: None,
    })?)?;
    match decode_server(socket.read().context("waiting for daemon welcome")?)? {
        welcome @ ServerMsg::Welcome { .. } => {
            let ServerMsg::Welcome {
                proto,
                env: actual,
                instance,
                ..
            } = &welcome
            else {
                unreachable!()
            };
            let (proto, instance) = (*proto, instance.clone());
            if proto != PROTOCOL_VERSION {
                bail!(Rejected(format!(
                    "daemon protocol {proto}, client protocol {PROTOCOL_VERSION}"
                )));
            }
            if let Endpoint::Local { env, .. } = endpoint
                && env != actual
            {
                bail!(Rejected(format!(
                    "connected to environment '{actual}', expected '{env}'"
                )));
            }
            Ok((socket, instance, welcome))
        }
        ServerMsg::Error { message } => bail!(Rejected(message)),
        _ => bail!("expected a welcome from the daemon"),
    }
}

pub fn attach(
    stream: Stream,
    endpoint: Endpoint,
) -> Result<(impl Fn(ClientMsg) + use<>, Receiver<AppEvent>)> {
    let (mut socket, mut instance, welcome) = open_welcomed(stream, &endpoint)?;
    let (send, mut outgoing) = mpsc::channel();
    let active = Arc::new(Mutex::new(Some(send)));
    let client = Arc::downgrade(&active);
    let (incoming, messages) = mpsc::sync_channel(64);
    incoming.send(AppEvent::Server(welcome))?;
    let idle = endpoint.remote().then_some(LINK_IDLE);
    std::thread::spawn(move || {
        loop {
            let _ = pump(socket, outgoing, idle, |frame| {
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
            // A TLS daemon is retried with backoff until it answers: the pane
            // offsets the client resubscribes with survive any outage. A plain
            // loopback link gets one attempt (see `RemoteUrl::reconnect`).
            let policy = endpoint.reconnect();
            let started = Instant::now();
            let mut failures = 0;
            loop {
                let attempt = endpoint
                    .connect()
                    .map_err(anyhow::Error::from)
                    .and_then(|stream| open_welcomed(stream, &endpoint));
                match attempt {
                    Ok((next, next_instance, welcome)) => {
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
                            || incoming.send(AppEvent::Server(welcome)).is_err()
                        {
                            return;
                        }
                        break;
                    }
                    Err(error) if error.downcast_ref::<Rejected>().is_some() => {
                        let _ = incoming.send(AppEvent::ServerDisconnected {
                            reason: Some(format!("{error:#}")),
                        });
                        return;
                    }
                    Err(_) => {}
                }
                failures += 1;
                let Some(wait) = policy.retry_after(failures, started.elapsed()) else {
                    let reason = match (&endpoint, policy) {
                        (Endpoint::Remote { url, .. }, Reconnect::Once) => Some(format!(
                            "the link to {url} dropped; plain loopback links do not \
                             auto-reconnect because the server cannot be authenticated. \
                             Run perch again to reconnect, or pair over https:// (e.g. \
                             tailscale serve) instead of a port tunnel"
                        )),
                        _ => None,
                    };
                    let _ = incoming.send(AppEvent::ServerDisconnected { reason });
                    return;
                };
                if client.strong_count() == 0 {
                    return;
                }
                std::thread::sleep(wait);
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
// With `idle`, a link that delivers no frame for that long is an error; the
// client pings at a third of it so the daemon always has something to answer.
fn pump(
    mut socket: WebSocket<Stream>,
    outgoing: Receiver<ClientMsg>,
    idle: Option<Duration>,
    mut receive: impl FnMut(Message) -> Result<bool>,
) -> Result<()> {
    socket.get_mut().set_read_timeout(Some(READ_INTERVAL))?;
    let mut last_seen = Instant::now();
    let mut next_ping = last_seen;
    loop {
        if let Some(idle) = idle {
            let now = Instant::now();
            ensure!(
                now.duration_since(last_seen) < idle,
                "no frame from the daemon for {idle:?}"
            );
            if now >= next_ping {
                socket.send(Message::Ping(Default::default()))?;
                next_ping = now + idle / 3;
            }
        }
        for _ in 0..32 {
            match outgoing.try_recv() {
                Ok(message) => socket.send(encode_client(&message)?)?,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        let frame = socket.read();
        if frame.is_ok() {
            last_seen = Instant::now();
        }
        match frame {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_events_decode_over_the_socket() {
        let msg = ServerMsg::AgentEvents {
            pane: 7,
            agent: "a1".into(),
            reset: true,
            events: vec![
                serde_json::value::RawValue::from_string(
                    r#"{"id":1,"kind":"text","text":"hi"}"#.into(),
                )
                .unwrap(),
            ],
        };
        let text = serde_json::to_string(&msg).unwrap();
        match decode_server(Message::Text(text.into())).unwrap() {
            ServerMsg::AgentEvents {
                pane,
                agent,
                reset,
                events,
            } => {
                assert_eq!((pane, agent.as_str(), reset), (7, "a1", true));
                assert_eq!(events[0].get(), r#"{"id":1,"kind":"text","text":"hi"}"#);
            }
            other => panic!("decoded as {other:?}"),
        }
        assert!(decode_server(Message::Text(r#"{"t":"nope"}"#.into())).is_err());
    }

    #[test]
    fn silent_link_is_dropped_after_the_idle_limit() {
        let (client, server) = UnixStream::pair().unwrap();
        // The peer completes the upgrade, then goes silent without closing,
        // like a half-open TCP connection behind a dead network.
        let peer = std::thread::spawn(move || {
            let socket = tungstenite::accept(server).unwrap();
            std::thread::sleep(Duration::from_secs(2));
            drop(socket);
        });
        let (socket, _) = tungstenite::client("ws://localhost/", Stream::Unix(client)).unwrap();
        let (_send, outgoing) = mpsc::channel();
        let started = Instant::now();
        let error = pump(socket, outgoing, Some(Duration::from_millis(300)), |_| {
            Ok(true)
        })
        .unwrap_err();
        assert!(error.to_string().contains("no frame"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(1));
        peer.join().unwrap();
    }

    #[test]
    fn https_maps_to_wss_and_http_to_ws() {
        let url = RemoteUrl::parse("https://box.tail1234.ts.net").unwrap();
        assert_eq!(url.ws_url(), "wss://box.tail1234.ts.net/");
        assert_eq!(url.authority(), "box.tail1234.ts.net");
        assert_eq!(url.to_string(), "https://box.tail1234.ts.net");
        // wss, a trailing path, case and the default port all name the same daemon.
        assert_eq!(
            RemoteUrl::parse("WSS://Box.tail1234.ts.net:443/").unwrap(),
            url
        );
        let port = RemoteUrl::parse("https://box.tail1234.ts.net:8443").unwrap();
        assert_eq!(port.ws_url(), "wss://box.tail1234.ts.net:8443/");
        assert_eq!(port.authority(), "box.tail1234.ts.net:8443");
        assert_ne!(port, url);

        let plain = RemoteUrl::parse("http://127.0.0.1:7878/").unwrap();
        assert_eq!(plain.ws_url(), "ws://127.0.0.1:7878/");
        assert_eq!(plain.authority(), "127.0.0.1:7878");
        assert_eq!(RemoteUrl::parse("ws://127.0.0.1:7878").unwrap(), plain);
        // TLS and plain on the same host:port are different daemons.
        assert_ne!(RemoteUrl::parse("https://127.0.0.1:7878").unwrap(), plain);
    }

    #[test]
    fn plain_ws_to_a_non_loopback_host_is_refused() {
        for url in [
            "ws://box.tail1234.ts.net:7878",
            "http://example.com",
            "http://100.64.0.1:7878",
            "ws://10.0.0.2:7878/",
            "ws://[2001:db8::1]:7878",
            "http://localhost.example.com:7878",
        ] {
            let error = RemoteUrl::parse(url).unwrap_err().to_string();
            assert!(
                error.contains("refusing to send a device token"),
                "{url}: {error}"
            );
        }
    }

    #[test]
    fn plain_ws_to_loopback_is_still_allowed() {
        for url in [
            "ws://127.0.0.1:7878",
            "http://127.0.0.1:7878/",
            "http://localhost:7878",
            "ws://[::1]:7878",
        ] {
            let parsed = RemoteUrl::parse(url).unwrap();
            assert!(!parsed.tls, "{url}");
        }
        assert_eq!(
            RemoteUrl::parse("ws://[::1]:7878").unwrap().ws_url(),
            "ws://[::1]:7878/"
        );
    }

    #[test]
    fn malformed_urls_are_refused() {
        for url in [
            "127.0.0.1:7878",
            "ftp://127.0.0.1:1",
            "https://",
            "https://:443",
            "http://user@127.0.0.1:1",
            "https://host:0",
            "https://host:http",
            "ws://[::1:7878",
        ] {
            assert!(RemoteUrl::parse(url).is_err(), "{url}");
        }
    }

    #[test]
    fn token_key_includes_the_scheme() {
        let key = |url: &str| RemoteUrl::parse(url).unwrap().token_key();
        assert_eq!(key("http://127.0.0.1:7878"), "ws://127.0.0.1:7878");
        assert_eq!(key("https://127.0.0.1:7878"), "wss://127.0.0.1:7878");
        assert_ne!(key("ws://127.0.0.1:7878"), key("wss://127.0.0.1:7878"));
        assert_ne!(key("http://localhost"), key("https://localhost"));
        assert_eq!(key("ws://LOCALHOST:7878/"), key("http://localhost:7878"));
        assert_eq!(
            key("https://box.tail1234.ts.net:443"),
            "wss://box.tail1234.ts.net"
        );
    }

    #[test]
    fn plain_remote_stops_after_the_first_failed_reconnect() {
        let plain = Endpoint::Remote {
            url: RemoteUrl::parse("ws://127.0.0.1:7878").unwrap(),
            token: "t".into(),
        };
        assert_eq!(plain.reconnect(), Reconnect::Once);
        assert_eq!(plain.reconnect().retry_after(1, Duration::ZERO), None);
    }

    #[test]
    fn tls_remote_keeps_retrying_with_backoff() {
        let tls = Endpoint::Remote {
            url: RemoteUrl::parse("wss://box.tail1234.ts.net").unwrap(),
            token: "t".into(),
        };
        let policy = tls.reconnect();
        assert_eq!(policy, Reconnect::Backoff);
        let waits: Vec<_> = (1..=6)
            .map(|failures| policy.retry_after(failures, Duration::from_secs(3600)))
            .collect();
        assert_eq!(
            waits,
            [250, 500, 1000, 2000, 4000, 5000].map(|ms| Some(Duration::from_millis(ms)))
        );
        assert_eq!(
            policy.retry_after(u32::MAX, Duration::MAX),
            Some(BACKOFF_MAX)
        );
    }

    #[test]
    fn local_retries_only_within_the_handshake_window() {
        let local = Endpoint::local("pc", PathBuf::from("/nonexistent"));
        let policy = local.reconnect();
        assert_eq!(policy, Reconnect::Window);
        assert!(policy.retry_after(1, Duration::ZERO).is_some());
        assert_eq!(policy.retry_after(20, HANDSHAKE_TIMEOUT), None);
    }

    #[test]
    fn remote_request_uses_wss_and_a_bearer_header() {
        let endpoint = Endpoint::Remote {
            url: RemoteUrl::parse("https://box.tail1234.ts.net").unwrap(),
            token: "t".into(),
        };
        let request = endpoint.request().unwrap();
        assert_eq!(request.uri().to_string(), "wss://box.tail1234.ts.net/");
        assert_eq!(request.headers()["host"], "box.tail1234.ts.net");
        assert!(request.headers()["authorization"].is_sensitive());
    }

    /// Live: a verified rustls handshake and a WebSocket round trip against a
    /// public wss endpoint. `cargo test -- --ignored live_`
    #[test]
    #[ignore = "needs the internet"]
    fn live_wss_round_trip_over_verified_tls() {
        let url = RemoteUrl::parse("wss://echo.websocket.org").unwrap();
        let stream = url.connect().unwrap();
        assert!(matches!(stream, Stream::Tls(_)));
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let (mut socket, response) = tungstenite::client(url.ws_url(), stream).unwrap();
        assert_eq!(response.status(), 101);
        socket.send(Message::text("perch tls check")).unwrap();
        for _ in 0..4 {
            if let Message::Text(text) = socket.read().unwrap()
                && text.as_str() == "perch tls check"
            {
                println!("echoed over verified TLS: {text}");
                return;
            }
        }
        panic!("no echo");
    }

    /// Live: a certificate that does not chain to a webpki root is refused.
    #[test]
    #[ignore = "needs the internet"]
    fn live_self_signed_certificate_is_refused() {
        let error = RemoteUrl::parse("https://self-signed.badssl.com")
            .unwrap()
            .connect()
            .err()
            .expect("an untrusted certificate must fail the handshake");
        println!("{error}");
        assert!(error.to_string().contains("TLS handshake"), "{error}");
    }

    #[test]
    fn interrupted_reads_and_writes_are_retried() {
        let mut left = 2;
        let got = super::retry(|| {
            if left > 0 {
                left -= 1;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            Ok(7)
        });
        assert_eq!(got.unwrap(), 7);
        let err = super::retry(|| Err::<(), _>(io::Error::from(io::ErrorKind::TimedOut)));
        assert_eq!(err.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}

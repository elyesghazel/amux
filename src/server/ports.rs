//! Port previews (#47): a development server a pane's processes listen on is
//! opened through the daemon at `/port/<cap>/<port>/`.
//!
//! The page a dev server sends is written by agents, so it must never run as
//! the web client's origin: every proxied response carries a CSP `sandbox`
//! (an opaque origin without cookies, storage or same-origin access to the
//! daemon), and the client frames it with the same sandbox. An opaque origin
//! sends no cookies, so the only credential is `<cap>`: a random value per
//! pane, handed to full-scope clients and to the pane itself as
//! `PERCH_PREVIEW_BASE`, so a dev server can be told its public base path.
//!
//! Only TCP ports that processes inside the pane listen on (on loopback or
//! any address) can be reached, so a link can't be pointed at other services
//! of this machine.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpStream};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::layout::PaneId;
use crate::proto::PaneToken;

use super::ServerEvent;
use super::files::request_head;
use super::remote::{Head, Remote};

/// The request target every port preview starts with.
pub const PREFIX: &str = "/port/";
/// The pane's base path for its previews; a server on port P is at `<base>P/`.
pub const BASE_ENV: &str = "PERCH_PREVIEW_BASE";
/// Proxied connections open at once. A dev server's page loads many modules;
/// each request is its own upstream connection.
const MAX_CONNECTIONS: usize = 64;
const MAX_RESPONSE_HEAD: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Time the upstream has for its response head.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });
/// How long a port found listening stays trusted before /proc is read again.
const LISTEN_CACHE: Duration = Duration::from_secs(2);
/// Bounds of one listing, which runs on the actor: an agent decides how
/// many processes and sockets its pane has.
const MAX_PROCS: usize = 32_768;
const MAX_MEMBERS: usize = 256;
const MAX_FDS: usize = 1024;
/// A plain proxied response that moves no byte this long is dropped.
const IDLE: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 300 });
/// Sandbox flags of every proxied document. Never `allow-same-origin` or
/// `allow-top-navigation`.
pub const SANDBOX: &str = "allow-scripts allow-forms allow-popups allow-modals allow-downloads";

/// Request headers never passed on: perch's own credentials, hop-by-hop
/// headers, and what a proxy in front of the daemon says about the user.
const DROP_REQUEST: &[&str] = &[
    "host",
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authorization",
    "cookie",
    "authorization",
    "origin",
    "referer",
    "upgrade",
    "forwarded",
    "via",
    "x-real-ip",
    "true-client-ip",
    "cf-connecting-ip",
    "sec-fetch-site",
];

/// The only response headers passed on: what a browser needs to read and
/// cache the body. Anything else could act on the daemon's whole origin
/// (cookies, `Clear-Site-Data`, `NEL`/`Report-To`, `Service-Worker-Allowed`,
/// HSTS, client hints, ...), so new headers stay out by default.
const KEEP_RESPONSE: &[&str] = &[
    "content-type",
    "content-length",
    "content-encoding",
    "content-language",
    "content-disposition",
    "content-range",
    "accept-ranges",
    "transfer-encoding",
    "cache-control",
    "expires",
    "pragma",
    "etag",
    "last-modified",
    "vary",
    "location",
    "date",
    "age",
    "content-security-policy",
    "x-content-type-options",
    "sec-websocket-accept",
    "sec-websocket-protocol",
    "sec-websocket-extensions",
];

/// A new pane's preview capability, also put into its environment.
pub fn new_cap(env: &mut Vec<(String, String)>) -> Result<PaneToken, String> {
    let cap = PaneToken::generate().map_err(|e| format!("preview token: {e}"))?;
    push_env(env, &cap);
    Ok(cap)
}

pub fn push_env(env: &mut Vec<(String, String)>, cap: &PaneToken) {
    env.retain(|(key, _)| key != BASE_ENV);
    env.push((BASE_ENV.into(), base(cap)));
}

pub fn base(cap: &PaneToken) -> String {
    format!("{PREFIX}{}/", cap.expose())
}

/// Whether a request head is for a port preview.
pub fn handles(head: &[u8]) -> bool {
    head.split(|byte| *byte == b' ')
        .nth(1)
        .is_some_and(|target| target.starts_with(PREFIX.as_bytes()))
}

/// A TCP port a process inside a pane listens on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listening {
    pub port: u16,
    /// The listening process's name (`comm`).
    pub name: String,
    /// Where the proxy connects: the loopback address of the family it
    /// listens on.
    #[serde(skip)]
    pub addr: SocketAddr,
}

/// Every TCP port processes inside the pane whose first process is `root`
/// listen on, on loopback or any address, lowest first.
#[cfg(target_os = "linux")]
pub fn listening(root: u32) -> Vec<Listening> {
    let members = pane_processes(root);
    if members.is_empty() {
        return Vec::new();
    }
    let mut owners: HashMap<u64, u32> = HashMap::new();
    for pid in members.iter().take(MAX_MEMBERS) {
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for fd in fds.flatten().take(MAX_FDS) {
            let Ok(link) = std::fs::read_link(fd.path()) else {
                continue;
            };
            if let Some(inode) = link
                .to_str()
                .and_then(|l| l.strip_prefix("socket:["))
                .and_then(|l| l.strip_suffix(']'))
                .and_then(|l| l.parse().ok())
            {
                owners.entry(inode).or_insert(*pid);
            }
        }
    }
    let uid = crate::ipc::uid();
    let mut found: Vec<Listening> = Vec::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = std::fs::read_to_string(table) else {
            continue;
        };
        for (addr, owner_uid, inode) in listeners(&text) {
            let Some(pid) = owners.get(&inode) else {
                continue;
            };
            if owner_uid != uid || found.iter().any(|l| l.port == addr.port()) {
                continue;
            }
            let Some(target) = connect_addr(addr) else {
                continue;
            };
            let name = process_name(*pid);
            found.push(Listening {
                port: addr.port(),
                name,
                addr: target,
            });
        }
    }
    found.sort_by_key(|l| l.port);
    found
}

/// The program's file name (argv[0]); `comm` when that is unreadable. Node
/// renames its main thread, so `comm` alone says "MainThread".
#[cfg(target_os = "linux")]
fn process_name(pid: u32) -> String {
    let argv0 = std::fs::read(format!("/proc/{pid}/cmdline"))
        .ok()
        .and_then(|raw| {
            let first = raw.split(|b| *b == 0).next()?.to_vec();
            let text = String::from_utf8(first).ok()?;
            let name = text.rsplit('/').next()?.to_owned();
            (!name.is_empty()).then_some(name)
        });
    let name = argv0.unwrap_or_else(|| {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default()
    });
    name.trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect()
}

#[cfg(not(target_os = "linux"))]
pub fn listening(_root: u32) -> Vec<Listening> {
    Vec::new()
}

/// `root` and every process below it, by parent or by `root`'s session (a
/// double-forked server keeps the session it was started in).
#[cfg(target_os = "linux")]
fn pane_processes(root: u32) -> HashSet<u32> {
    let Ok(procs) = std::fs::read_dir("/proc") else {
        return HashSet::new();
    };
    let mut parents: HashMap<u32, u32> = HashMap::new();
    let mut members = HashSet::from([root]);
    for pid in procs
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
        .take(MAX_PROCS)
    {
        if let Some((_, parent, session)) = super::reaper::proc_stat(pid) {
            if session == root {
                members.insert(pid);
            }
            parents.insert(pid, parent);
        }
    }
    let pids: Vec<u32> = parents.keys().copied().collect();
    for pid in pids {
        let mut chain = Vec::new();
        let mut current = pid;
        for _ in 0..64 {
            if members.contains(&current) {
                members.extend(chain);
                break;
            }
            chain.push(current);
            match parents.get(&current) {
                Some(&parent) if parent > 1 => current = parent,
                _ => break,
            }
        }
    }
    members
}

/// The uid that owns the socket listening on `port` (#79), to tell a local
/// runtime from another user's process on the same port.
pub(super) fn listener_uid(port: u16) -> Option<u32> {
    ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .find_map(|table| {
            let text = std::fs::read_to_string(table).ok()?;
            listeners(&text)
                .into_iter()
                .find(|(addr, _, _)| addr.port() == port)
                .map(|(_, uid, _)| uid)
        })
}

/// The LISTEN sockets of a /proc/net/tcp{,6} table: address, uid, inode.
fn listeners(table: &str) -> Vec<(SocketAddr, u32, u64)> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 10 || fields[3] != "0A" {
                return None;
            }
            Some((
                parse_addr(fields[1])?,
                fields[7].parse().ok()?,
                fields[9].parse().ok()?,
            ))
        })
        .collect()
}

/// An address as the kernel prints it: 32-bit words in host byte order.
fn parse_addr(text: &str) -> Option<SocketAddr> {
    let (ip, port) = text.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let word = |chunk: &str| u32::from_str_radix(chunk, 16).ok().map(u32::to_ne_bytes);
    let ip = match ip.len() {
        8 => IpAddr::V4(Ipv4Addr::from(word(ip)?)),
        32 => {
            let mut octets = [0u8; 16];
            for (i, out) in octets.chunks_mut(4).enumerate() {
                out.copy_from_slice(&word(ip.get(i * 8..i * 8 + 8)?)?);
            }
            IpAddr::V6(Ipv6Addr::from(octets))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

/// The loopback address that reaches a listener bound to `addr`, or `None`
/// when it is bound to a specific other address.
fn connect_addr(addr: SocketAddr) -> Option<SocketAddr> {
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_loopback() || ip.is_unspecified() => {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        }
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(v4) if v4.is_loopback() => IpAddr::V4(v4),
            Some(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            Some(_) => return None,
            None if ip.is_loopback() || ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            None => return None,
        },
        IpAddr::V4(_) => return None,
    };
    Some(SocketAddr::new(ip, addr.port()))
}

/// Whether the dev server gets the path without (`Strip`) or with (`Keep`,
/// it was started with `PERCH_PREVIEW_BASE` as its base) the preview prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Strip,
    Keep,
}

/// What the proxy remembers between connections.
#[derive(Default)]
pub struct Ports {
    open: AtomicUsize,
    listening: Mutex<HashMap<(PaneId, u16), (SocketAddr, Instant)>>,
    modes: Mutex<HashMap<(PaneId, u16), Mode>>,
}

struct Permit<'a>(&'a AtomicUsize);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Ports {
    fn permit(&self) -> Option<Permit<'_>> {
        let open = self.open.fetch_add(1, Ordering::AcqRel);
        let permit = Permit(&self.open);
        (open < MAX_CONNECTIONS).then_some(permit)
    }

    fn mode(&self, key: (PaneId, u16)) -> Mode {
        *self
            .modes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .unwrap_or(&Mode::Strip)
    }

    fn set_mode(&self, key: (PaneId, u16), mode: Mode) {
        let mut modes = self.modes.lock().unwrap_or_else(|e| e.into_inner());
        if modes.len() > 1024 {
            modes.clear();
        }
        modes.insert(key, mode);
    }

    /// The address of `port` when a process of the pane listens on it.
    fn target(&self, pane: PaneId, root: u32, port: u16) -> Option<SocketAddr> {
        let now = Instant::now();
        {
            let cache = self.listening.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((addr, at)) = cache.get(&(pane, port))
                && now.duration_since(*at) < LISTEN_CACHE
            {
                return Some(*addr);
            }
        }
        let found = listening(root);
        let mut cache = self.listening.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(p, _), (_, at)| *p != pane && now.duration_since(*at) < LISTEN_CACHE);
        for l in &found {
            cache.insert((pane, l.port), (l.addr, now));
        }
        found.iter().find(|l| l.port == port).map(|l| l.addr)
    }
}

/// A parsed `/port/<cap>/<port><rest>` target.
#[derive(Debug, PartialEq, Eq)]
struct Target<'a> {
    cap: &'a str,
    port: u16,
    /// Starts with `/` (or `?`), or is empty for a bare `/port/<cap>/<port>`.
    rest: &'a str,
}

fn parse_target(target: &str) -> Option<Target<'_>> {
    let after = target.strip_prefix(PREFIX)?;
    let (cap, after) = after.split_once('/')?;
    if cap.is_empty()
        || cap.len() > 64
        || !cap
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    let digits = after.bytes().take_while(u8::is_ascii_digit).count();
    let (port, rest) = after.split_at(digits);
    if port.is_empty() || port.len() > 5 || port.starts_with('0') {
        return None;
    }
    let port: u16 = port.parse().ok().filter(|p| *p > 0)?;
    if !(rest.is_empty() || rest.starts_with('/') || rest.starts_with('?')) {
        return None;
    }
    Some(Target { cap, port, rest })
}

/// How the proxy asks the actor which pane a capability belongs to.
pub type Lookup<'a> = &'a dyn Fn(&str) -> Option<(PaneId, u32)>;

/// Ask the actor for the pane of `cap` and its first process.
pub fn ask_actor(events: &SyncSender<ServerEvent>, cap: &str) -> Option<(PaneId, u32)> {
    let (send, reply) = mpsc::channel();
    events
        .send(ServerEvent::PreviewTarget(cap.to_owned(), send))
        .ok()?;
    reply.recv_timeout(Duration::from_secs(10)).ok().flatten()
}

/// Serve one proxied request. `buffered` is the request head followed by any
/// bytes already read past it.
pub fn serve(
    client: &TcpStream,
    buffered: &[u8],
    remote: &Remote,
    ports: &Ports,
    lookup: Lookup,
) -> io::Result<()> {
    let Some(end) = buffered
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4)
    else {
        return plain(client, 431, "request head too large");
    };
    let (head, rest) = buffered.split_at(end);
    let Ok(parsed) = request_head(head) else {
        return plain(client, 400, "bad request");
    };
    let pairs = parsed.headers();
    // Nothing that could start another header or request upstream.
    let control = |text: &str| text.chars().any(|c| c.is_control() && c != '\t');
    let token = !parsed.method.is_empty() && parsed.method.bytes().all(|b| b.is_ascii_alphabetic());
    if !token
        || control(parsed.target)
        || pairs
            .iter()
            .any(|(name, value)| control(name) || control(value))
    {
        return plain(client, 400, "bad request");
    }
    let has = |wanted: &str| {
        pairs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(wanted))
    };
    if has("content-length") && has("transfer-encoding") {
        return plain(client, 400, "Content-Length and Transfer-Encoding together");
    }
    let host_ok = Head::from_pairs(pairs.iter().copied())
        .ok()
        .is_some_and(|h| remote.check_host(&h).is_ok());
    if !host_ok {
        return plain(client, 403, "this host is not allowed");
    }
    let Some(target) = parse_target(parsed.target) else {
        return plain(client, 404, "not found");
    };
    let Some((pane, root)) = lookup(target.cap) else {
        return plain(client, 404, "no such preview");
    };
    let Some(_permit) = ports.permit() else {
        return plain(client, 503, "too many preview connections");
    };
    let Some(addr) = ports.target(pane, root, target.port) else {
        return plain(
            client,
            502,
            &format!("nothing in this pane listens on port {}", target.port),
        );
    };
    let prefix = format!("{PREFIX}{}/{}", target.cap, target.port);
    if target.rest.is_empty() || target.rest.starts_with('?') {
        // Relative links resolve against a folder: always end in `/`.
        let location = format!("{prefix}/{}", target.rest);
        return redirect(client, &location);
    }
    let upgrade = pairs
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("upgrade"));
    let has_body = pairs.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("transfer-encoding")
            || (name.eq_ignore_ascii_case("content-length") && value.trim() != "0")
    });
    let key = (pane, target.port);
    let mode = ports.mode(key);
    let path = |mode: Mode| match mode {
        Mode::Strip => target.rest.to_owned(),
        Mode::Keep => format!("{prefix}{}", target.rest),
    };
    let build =
        |mode: Mode| upstream_head(parsed.method, &path(mode), &pairs, target.port, upgrade);
    let retry = mode == Mode::Strip && !has_body && matches!(parsed.method, "GET" | "HEAD");
    let (mut upstream, mut response, mut extra) = match exchange(addr, &build(mode), rest) {
        Ok(found) => found,
        Err(_) => return plain(client, 502, "the dev server did not answer"),
    };
    if retry && wants_base(&response, &prefix) {
        // The server was started with PERCH_PREVIEW_BASE: ask again with it.
        if let Ok(found) = exchange(addr, &build(Mode::Keep), rest)
            && status(&found.1) != Some(404)
        {
            ports.set_mode(key, Mode::Keep);
            (upstream, response, extra) = found;
        }
    }
    let switched = status(&response) == Some(101) && upgrade;
    let mut out = client.try_clone()?;
    out.write_all(&rewrite_response(
        &response,
        &prefix,
        ports.mode(key),
        switched,
    ))?;
    out.write_all(&extra)?;
    tunnel(client, upstream, switched)
}

/// Whether a stripped request's answer says the server wants its base path:
/// a 404, or a redirect into the preview prefix (Vite with `--base`).
fn wants_base(response: &[u8], prefix: &str) -> bool {
    match status(response) {
        Some(404) => true,
        Some(301 | 302 | 303 | 307 | 308) => header(response, "location")
            .is_some_and(|location| location.starts_with(&format!("{prefix}/"))),
        _ => false,
    }
}

fn upstream_head(
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    port: u16,
    upgrade: bool,
) -> Vec<u8> {
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: localhost:{port}\r\n");
    for (name, value) in headers {
        if name.contains(['\r', '\n']) || value.contains(['\r', '\n']) {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if DROP_REQUEST.contains(&lower.as_str())
            || lower.starts_with("x-forwarded-")
            || lower.starts_with("tailscale-")
            || lower.starts_with("proxy-")
        {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if upgrade {
        let kind = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("upgrade"))
            .map_or("websocket", |(_, value)| value);
        head.push_str(&format!(
            "Connection: Upgrade\r\nUpgrade: {kind}\r\nOrigin: http://localhost:{port}\r\n"
        ));
    } else {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    head.into_bytes()
}

/// Send a request upstream and read its response head: the connection, the
/// head, and any body bytes read with it.
fn exchange(
    addr: SocketAddr,
    head: &[u8],
    body: &[u8],
) -> io::Result<(TcpStream, Vec<u8>, Vec<u8>)> {
    let mut upstream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
    upstream.set_nodelay(true)?;
    upstream.set_write_timeout(Some(RESPONSE_TIMEOUT))?;
    upstream.write_all(head)?;
    upstream.write_all(body)?;
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    loop {
        // Interim (1xx) responses other than 101 are dropped: browsers skip
        // them and would take the next head as it came, unrewritten.
        while let Some(end) = head_end(&buf) {
            let found = status(&buf[..end]);
            if matches!(found, Some(100..=199)) && found != Some(101) {
                buf.drain(..end);
                continue;
            }
            let extra = buf.split_off(end);
            upstream.set_read_timeout(None)?;
            upstream.set_write_timeout(None)?;
            return Ok((upstream, buf, extra));
        }
        if buf.len() > MAX_RESPONSE_HEAD {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        upstream.set_read_timeout(Some(left))?;
        let n = upstream.read(&mut chunk)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Where a response head ends: the first empty line, which browsers also
/// accept as a bare LF.
fn head_end(buf: &[u8]) -> Option<usize> {
    let crlf = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|at| at + 4);
    let lf = buf.windows(2).position(|w| w == b"\n\n").map(|at| at + 2);
    let lfcr = buf.windows(3).position(|w| w == b"\n\r\n").map(|at| at + 3);
    [crlf, lf, lfcr].into_iter().flatten().min()
}

fn status(response: &[u8]) -> Option<u16> {
    let line = response.split(|b| *b == b'\r').next()?;
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.split(' ');
    parts.next().filter(|v| v.starts_with("HTTP/1."))?;
    parts.next()?.parse().ok()
}

fn header<'a>(response: &'a [u8], wanted: &str) -> Option<&'a str> {
    std::str::from_utf8(response)
        .ok()?
        .split("\r\n")
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case(wanted))
        .map(|(_, value)| value.trim())
}

/// The response head as the client gets it: perch's rules in, what a dev
/// server may not say on the daemon's origin out.
fn rewrite_response(response: &[u8], prefix: &str, mode: Mode, switched: bool) -> Vec<u8> {
    let text = String::from_utf8_lossy(response);
    // Browsers also end a line at a bare LF: split there, so no header hides
    // behind another one, and drop any line with other control characters
    // or folded onto the previous one.
    let mut lines = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    let mut out = String::new();
    let first = lines.next().unwrap_or_default();
    match status(first.as_bytes()) {
        Some(_) if !first.chars().any(|c| c.is_control()) => out.push_str(first),
        _ => out.push_str("HTTP/1.1 502 Bad Gateway"),
    }
    out.push_str("\r\n");
    for line in lines {
        if line.is_empty()
            || line.starts_with([' ', '\t'])
            || line.chars().any(|c| c.is_control() && c != '\t')
        {
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.bytes().all(|b| b.is_ascii_graphic()) {
            continue;
        }
        let lower = name.trim().to_ascii_lowercase();
        if !KEEP_RESPONSE.contains(&lower.as_str()) {
            continue;
        }
        if lower == "location" {
            out.push_str(&format!(
                "Location: {}\r\n",
                location(value.trim(), prefix, mode)
            ));
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    if switched {
        out.push_str("Connection: Upgrade\r\nUpgrade: websocket\r\n");
    } else {
        out.push_str(&format!(
            "Content-Security-Policy: sandbox {SANDBOX}\r\n\
             Referrer-Policy: no-referrer\r\n\
             Access-Control-Allow-Origin: *\r\n\
             Connection: close\r\n"
        ));
    }
    out.push_str("\r\n");
    out.into_bytes()
}

/// A redirect inside the dev server stays inside its preview.
fn location(value: &str, prefix: &str, mode: Mode) -> String {
    let local = ["http://localhost", "http://127.0.0.1", "http://[::1]"]
        .iter()
        .find_map(|origin| value.strip_prefix(origin))
        .map(|rest| {
            // Drop an optional `:port`.
            let rest = rest
                .strip_prefix(':')
                .map_or(rest, |r| r.trim_start_matches(|c: char| c.is_ascii_digit()));
            if rest.is_empty() { "/" } else { rest }
        });
    let path = local.unwrap_or(value);
    if !path.starts_with('/') || path.starts_with("//") {
        return value.to_owned();
    }
    if mode == Mode::Keep || path.starts_with(&format!("{prefix}/")) {
        return path.to_owned();
    }
    format!("{prefix}{path}")
}

/// Copy both ways until either side is done. A plain request ends when the
/// upstream closes (it was asked to); an upgraded one when either side does.
fn tunnel(client: &TcpStream, upstream: TcpStream, switched: bool) -> io::Result<()> {
    let mut from_client = client.try_clone()?;
    let mut to_upstream = upstream.try_clone()?;
    from_client.set_read_timeout(None)?;
    let up = std::thread::spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_upstream);
        let _ = to_upstream.shutdown(Shutdown::Write);
    });
    let mut from_upstream = upstream;
    if switched {
        keepalive(client);
    } else {
        // A plain response that stalls this long is given up.
        from_upstream.set_read_timeout(Some(IDLE))?;
    }
    let mut to_client = client.try_clone()?;
    to_client.set_write_timeout(Some(IDLE))?;
    let _ = io::copy(&mut from_upstream, &mut to_client);
    // Done either way: the client's half ends too, which ends the other copy.
    let _ = client.shutdown(Shutdown::Both);
    let _ = from_upstream.shutdown(Shutdown::Both);
    let _ = up.join();
    Ok(())
}

/// Probe a long-lived (WebSocket) client so a peer that vanished without
/// closing doesn't hold its connection forever.
fn keepalive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let set = |level, name, value: libc::c_int| {
        // SAFETY: a valid socket and a c_int option value of the right size.
        unsafe {
            libc::setsockopt(
                fd,
                level,
                name,
                (&value as *const libc::c_int).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        }
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    #[cfg(target_os = "linux")]
    {
        set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 60);
        set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 15);
        set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 4);
    }
}

fn plain(client: &TcpStream, status: u16, message: &str) -> io::Result<()> {
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let body = format!("{message}\n");
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\nContent-Security-Policy: sandbox\r\n\
         X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut out = client.try_clone()?;
    out.write_all(head.as_bytes())?;
    out.write_all(body.as_bytes())?;
    let _ = out.shutdown(Shutdown::Write);
    Ok(())
}

fn redirect(client: &TcpStream, location: &str) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 308 Permanent Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\
         Content-Security-Policy: sandbox\r\nReferrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n"
    );
    let mut out = client.try_clone()?;
    out.write_all(head.as_bytes())?;
    let _ = out.shutdown(Shutdown::Write);
    Ok(())
}

/// Pane bookkeeping for the actor: find the pane of a capability.
pub fn matches(cap: &PaneToken, asked: &str) -> bool {
    !cap.expose().is_empty() && cap.matches(&PaneToken::new(asked.to_owned()))
}

#[cfg(test)]
#[path = "ports/tests.rs"]
mod tests;

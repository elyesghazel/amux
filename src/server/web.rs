//! The web client, embedded at build time and served on the TCP listener.
//!
//! Static GETs need no credentials, so the pairing page can load, and the
//! bundle holds nothing secret. They get the same `Host` and `Origin` checks as
//! the upgrade, the pre-auth deadlines and a strict CSP.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use rust_embed::RustEmbed;

use crate::protocol_version::{PROTOCOL_HEADER, PROTOCOL_VERSION};

use super::remote::{Head, Remote, reject_message};

/// `web/dist` when it was built before cargo ran (see build.rs), else a page
/// that says the web UI was not built.
#[cfg(perch_web)]
#[derive(RustEmbed)]
#[folder = "web/dist"]
struct Bundle;

#[cfg(not(perch_web))]
#[derive(RustEmbed)]
#[folder = "web/placeholder"]
struct Bundle;

/// A request head larger than this goes to the WebSocket handshake, which
/// refuses it as before.
const MAX_HEAD: usize = 16 * 1024;

/// What the next request on a TCP connection is, judged from its head.
pub enum Incoming {
    /// The peer closed, the gate shut the connection, or the head deadline
    /// passed before a full head arrived.
    Closed,
    /// A plain HTTP request: its complete head, and what of its body arrived
    /// with it.
    Plain { head: Vec<u8>, rest: Vec<u8> },
    /// A WebSocket upgrade, or a head the handshake should judge: every byte
    /// read so far, to be replayed to the handshake.
    Upgrade(Vec<u8>),
}

/// A socket a request head is read from, each read bounded by a timeout.
pub trait HeadSource: Read {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
}

impl HeadSource for &TcpStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, timeout)
    }
}

impl HeadSource for &UnixStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        UnixStream::set_read_timeout(self, timeout)
    }
}

impl<T: HeadSource> HeadSource for &mut T {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        (**self).set_read_timeout(timeout)
    }
}

/// Read the request head once, with blocking reads that each wait at most
/// until `deadline`, so a peer that sends half a head costs one sleeping
/// read, not a poll loop. The gate also shuts the socket at the head
/// deadline, which ends a blocked read. Bytes past the head stay in an
/// upgrade's buffer, so the handshake judges exactly what the peer sent.
pub fn read_head(mut stream: impl HeadSource, deadline: Instant) -> io::Result<Incoming> {
    let mut buf = vec![0u8; MAX_HEAD];
    let mut len = 0;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(Incoming::Closed);
        }
        stream.set_read_timeout(Some(left))?;
        let n = match stream.read(&mut buf[len..]) {
            Ok(0) => return Ok(Incoming::Closed),
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Ok(Incoming::Closed);
            }
            Err(error) => return Err(error),
        };
        // The end marker may straddle the previous read.
        let from = len.saturating_sub(3);
        len += n;
        if let Some(end) = find_head_end(&buf[from..len]).map(|end| from + end) {
            buf.truncate(len);
            if is_upgrade(&buf[..end]) {
                return Ok(Incoming::Upgrade(buf));
            }
            let rest = buf.split_off(end);
            return Ok(Incoming::Plain { head: buf, rest });
        }
        if len == MAX_HEAD {
            return Ok(Incoming::Upgrade(buf));
        }
    }
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4)
}

fn is_upgrade(head: &[u8]) -> bool {
    String::from_utf8_lossy(head)
        .split("\r\n")
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .any(|(name, _)| name.trim().eq_ignore_ascii_case("upgrade"))
}

/// A stream that first replays bytes already read from it, then reads on.
/// Hands a head read by [`read_head`] to the WebSocket handshake.
pub struct Prefixed<S> {
    prefix: Vec<u8>,
    at: usize,
    inner: S,
}

impl<S> Prefixed<S> {
    pub fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            at: 0,
            inner,
        }
    }

    pub fn get_ref(&self) -> &S {
        &self.inner
    }
}

impl<S: Read> Read for Prefixed<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let rest = &self.prefix[self.at..];
        if rest.is_empty() {
            return self.inner.read(buf);
        }
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.at += n;
        if self.at == self.prefix.len() {
            self.prefix = Vec::new();
            self.at = 0;
        }
        Ok(n)
    }
}

impl<S: Write> Write for Prefixed<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Serve one static request with this head, then close.
pub fn serve(mut stream: &TcpStream, remote: &Remote, head: &[u8]) -> io::Result<()> {
    let head = String::from_utf8_lossy(head);
    let response = respond(&head, remote);
    stream.write_all(&response)?;
    stream.flush()
}

/// The full response to a request head.
fn respond(head: &str, remote: &Remote) -> Vec<u8> {
    let mut lines = head.split("\r\n");
    let mut request = lines.next().unwrap_or_default().split(' ');
    let (method, target, version) = (request.next(), request.next(), request.next());
    if request.next().is_some() || !version.is_some_and(|v| v.starts_with("HTTP/1.")) {
        return error(400, "bad request");
    }
    let mut headers = Vec::new();
    for line in lines.filter(|line| !line.is_empty()) {
        let Some((name, value)) = line.split_once(':') else {
            return error(400, "bad header");
        };
        headers.push((name.trim(), value.trim()));
    }
    let checked = Head::from_pairs(headers.iter().copied())
        .and_then(|head| remote.check_static(&head).map(|()| head));
    let head = match checked {
        Ok(head) => head,
        Err(reject) => return error(reject.status(), reject_message(reject)),
    };
    let head_only = match method {
        Some("GET") => false,
        Some("HEAD") => true,
        _ => return error(405, "method not allowed"),
    };
    let path = match asset_path(target.unwrap_or_default()) {
        Ok(path) => path,
        Err(status) => return error(status, reason(status)),
    };
    let gzip = headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("accept-encoding")
            && value
                .split(',')
                .any(|coding| coding.split(';').next().unwrap_or("").trim() == "gzip")
    });
    let compressed = gzip.then(|| Bundle::get(&format!("{path}.gz"))).flatten();
    let (file, encoding) = match compressed {
        Some(file) => (file, Some("gzip")),
        None => match Bundle::get(&path) {
            Some(file) => (file, None),
            None => return error(404, "not found"),
        },
    };
    let cache = if path.starts_with("assets/") {
        // Vite puts a content hash in every file name under assets/.
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let mut extra = vec![
        ("Content-Type", content_type(&path).to_owned()),
        ("Cache-Control", cache.to_owned()),
        ("Vary", "Accept-Encoding".to_owned()),
    ];
    if path == "index.html" {
        extra.push((PROTOCOL_HEADER, PROTOCOL_VERSION.to_string()));
    }
    if let Some(encoding) = encoding {
        extra.push(("Content-Encoding", encoding.to_owned()));
    }
    let body: &[u8] = &file.data;
    let mut response = status_head(200, &csp(head.host), body.len(), &extra);
    if !head_only {
        response.extend_from_slice(body);
    }
    response
}

/// The embedded file for a request target: `/` is `index.html`. Anything that
/// could name a path outside the bundle is refused before the lookup: no
/// percent escapes, backslashes, dot segments or empty segments.
fn asset_path(target: &str) -> Result<String, u16> {
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    let Some(path) = path.strip_prefix('/') else {
        return Err(400);
    };
    if path.is_empty() {
        return Ok("index.html".into());
    }
    let allowed =
        |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'/');
    if !path.bytes().all(allowed) {
        return Err(400);
    }
    if path
        .split('/')
        .any(|segment| segment.is_empty() || segment.starts_with('.'))
    {
        return Err(400);
    }
    Ok(path.to_owned())
}

fn content_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("webmanifest") => "application/manifest+json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("webp") => "image/webp",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        Some("gz") => "application/gzip",
        _ => "application/octet-stream",
    }
}

/// The page may load its own assets and connect to its own host. File
/// previews use in-memory images and video, and a same-origin PDF worker.
/// xterm.js writes `<style>` elements at runtime, so styles may be inline.
/// `host` has passed the allowlist.
fn csp(host: Option<&str>) -> String {
    let safe = |host: &str| {
        host.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    };
    // CSP 3 lets 'self' match ws(s) on the same host; older WebKit needs it spelled out.
    let sockets = host
        .filter(|host| safe(host))
        .map(|host| format!(" ws://{host} wss://{host}"))
        .unwrap_or_default();
    // Port previews (#47) only; they run sandboxed with an opaque origin.
    let frames = host
        .filter(|host| safe(host))
        .map(|host| format!("http://{host}/port/ https://{host}/port/"))
        .unwrap_or_else(|| "'none'".into());
    format!(
        "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data: blob:; media-src blob:; worker-src 'self'; \
         font-src 'self'; connect-src 'self'{sockets}; \
         manifest-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'; \
         frame-src {frames}"
    )
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Error",
    }
}

fn status_head(status: u16, csp: &str, len: usize, extra: &[(&str, String)]) -> Vec<u8> {
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {len}\r\n\
         Content-Security-Policy: {csp}\r\nX-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\n\
         Cross-Origin-Opener-Policy: same-origin\r\nCross-Origin-Resource-Policy: same-origin\r\n\
         Connection: close\r\n",
        reason(status)
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    head.into_bytes()
}

fn error(status: u16, message: &str) -> Vec<u8> {
    let body = format!("{message}\n");
    let mut extra = vec![
        ("Content-Type", "text/plain; charset=utf-8".to_owned()),
        ("Cache-Control", "no-store".to_owned()),
    ];
    if status == 405 {
        extra.push(("Allow", "GET, HEAD".to_owned()));
    }
    let mut response = status_head(status, &csp(None), body.len(), &extra);
    response.extend_from_slice(body.as_bytes());
    response
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::net::TcpListener;

    use super::*;

    /// A socket that counts its reads.
    struct Counted<'a> {
        stream: &'a TcpStream,
        reads: usize,
    }

    impl Read for Counted<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            self.stream.read(buf)
        }
    }

    impl HeadSource for Counted<'_> {
        fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.stream.set_read_timeout(timeout)
        }
    }

    /// Reads that return these chunks, then time out.
    struct Chunks(VecDeque<Vec<u8>>);

    impl Read for Chunks {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let Some(mut chunk) = self.0.pop_front() else {
                return Err(io::ErrorKind::WouldBlock.into());
            };
            let n = chunk.len().min(buf.len());
            buf[..n].copy_from_slice(&chunk[..n]);
            if n < chunk.len() {
                self.0.push_front(chunk.split_off(n));
            }
            Ok(n)
        }
    }

    impl HeadSource for Chunks {
        fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> {
            Ok(())
        }
    }

    fn chunks(parts: &[&[u8]]) -> Chunks {
        Chunks(parts.iter().map(|part| part.to_vec()).collect())
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn connected() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    #[test]
    fn half_sent_head_sleeps_until_the_deadline() {
        let (mut client, server) = connected();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            .unwrap();
        let mut source = Counted {
            stream: &server,
            reads: 0,
        };
        let limit = Duration::from_millis(400);
        let start = Instant::now();
        let read = read_head(&mut source, start + limit).unwrap();
        let elapsed = start.elapsed();
        assert!(matches!(read, Incoming::Closed));
        assert!(
            elapsed >= limit && elapsed < limit + Duration::from_millis(300),
            "closed after {elapsed:?}"
        );
        // One read takes the partial head, the next sleeps until the
        // deadline. Polling would have read dozens of times.
        assert!(source.reads <= 3, "{} reads", source.reads);
    }

    #[test]
    fn closed_peer_ends_the_head_read() {
        let (mut client, server) = connected();
        client.write_all(b"GET / HTT").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let start = Instant::now();
        assert!(matches!(
            read_head(&server, later()).unwrap(),
            Incoming::Closed
        ));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn heads_are_classified_once_complete() {
        // The end marker straddles two reads; bytes after a plain head are
        // not part of it.
        let read = read_head(
            chunks(&[b"GET / HTTP/1.1\r\nHost: a\r\n\r", b"\nextra"]),
            later(),
        );
        let Ok(Incoming::Plain { head, rest }) = read else {
            panic!("expected a plain request");
        };
        assert_eq!(head, b"GET / HTTP/1.1\r\nHost: a\r\n\r\n");
        assert_eq!(rest, b"extra");

        // An upgrade keeps everything read, including a pipelined frame.
        let upgrade = b"GET / HTTP/1.1\r\nUpgrade: websocket\r\n\r\n\x81\x80";
        let read = read_head(chunks(&[&upgrade[..10], &upgrade[10..]]), later());
        let Ok(Incoming::Upgrade(prefix)) = read else {
            panic!("expected an upgrade");
        };
        assert_eq!(prefix, upgrade);

        // An oversized head goes to the handshake, which refuses it.
        let big = vec![b'G'; MAX_HEAD + 100];
        let Ok(Incoming::Upgrade(prefix)) = read_head(chunks(&[&big]), later()) else {
            panic!("expected the handshake to judge an oversized head");
        };
        assert_eq!(prefix.len(), MAX_HEAD);

        // A read that times out before the head is complete closes.
        assert!(matches!(
            read_head(chunks(&[b"GET / HTTP/1.1\r\n"]), later()),
            Ok(Incoming::Closed)
        ));
        assert!(matches!(
            read_head(chunks(&[]), Instant::now()),
            Ok(Incoming::Closed)
        ));
    }

    #[test]
    fn prefixed_replays_the_prefix_then_reads_on() {
        let mut stream = Prefixed::new(b"head".to_vec(), &b" and body"[..]);
        let mut first = [0u8; 2];
        stream.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"he");
        let mut rest = String::new();
        stream.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "ad and body");
    }

    #[test]
    fn asset_paths_cannot_leave_the_bundle() {
        assert_eq!(asset_path("/").unwrap(), "index.html");
        assert_eq!(asset_path("/?x=1").unwrap(), "index.html");
        assert_eq!(asset_path("/assets/a-1.js").unwrap(), "assets/a-1.js");
        for bad in [
            "/../Cargo.toml",
            "/assets/../../Cargo.toml",
            "/%2e%2e/Cargo.toml",
            "/%2e%2e/",
            "/.env",
            "/assets//x.js",
            "/assets/",
            "/a\\..\\b",
            "http://evil.test/",
            "*",
            "",
        ] {
            assert!(asset_path(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn content_types_match_extensions() {
        assert_eq!(content_type("index.html"), "text/html; charset=utf-8");
        assert_eq!(
            content_type("assets/index-1.js"),
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            content_type("assets/index-1.css"),
            "text/css; charset=utf-8"
        );
        assert_eq!(content_type("LICENSE"), "application/octet-stream");
    }

    #[test]
    fn csp_never_echoes_unsafe_host_characters() {
        assert!(csp(Some("127.0.0.1:7878")).contains("ws://127.0.0.1:7878 wss://127.0.0.1:7878"));
        let policy = csp(Some("a; script-src *"));
        assert!(!policy.contains("script-src *"), "{policy}");
        assert!(policy.contains("frame-ancestors 'none'"));
        assert!(!policy.contains("'unsafe-eval'"));
        assert!(policy.contains("script-src 'self';"));
    }

    /// The home screen icons (#103): index.html links the full-bleed Apple
    /// icon, the manifest lists PNGs (iOS and older Android ignore SVG) plus a
    /// maskable one, every listed file exists, and the colours are the v2
    /// canvas and chrome.
    #[test]
    fn home_screen_icons_are_listed_and_present() {
        let public = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/public");
        let index = std::fs::read_to_string(public.join("../index.html")).unwrap();
        assert!(index.contains(r#"<link rel="apple-touch-icon" href="/apple-touch-icon.png" />"#));
        let manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(public.join("manifest.webmanifest")).unwrap())
                .unwrap();
        assert_eq!(manifest["background_color"], "#0f0f10");
        assert_eq!(manifest["theme_color"], "#141415");
        let icons = manifest["icons"].as_array().unwrap();
        let png = |size: &str, purpose: &str| {
            icons.iter().any(|icon| {
                icon["type"] == "image/png" && icon["sizes"] == size && icon["purpose"] == purpose
            })
        };
        assert!(png("192x192", "any") && png("512x512", "any") && png("512x512", "maskable"));
        let mut files: Vec<(&str, &str)> = icons
            .iter()
            .map(|i| (i["src"].as_str().unwrap(), i["sizes"].as_str().unwrap()))
            .collect();
        files.push(("/apple-touch-icon.png", "180x180"));
        for (src, sizes) in files {
            let data = std::fs::read(public.join(src.trim_start_matches('/'))).unwrap();
            if !src.ends_with(".png") {
                continue;
            }
            assert_eq!(&data[..8], b"\x89PNG\r\n\x1a\n", "{src}");
            assert_eq!(content_type(src), "image/png");
            // IHDR holds the size the manifest claims; no text or EXIF chunks.
            let width = u32::from_be_bytes(data[16..20].try_into().unwrap());
            let height = u32::from_be_bytes(data[20..24].try_into().unwrap());
            assert_eq!(format!("{width}x{height}"), sizes, "{src}");
            let mut at = 8;
            while at + 8 <= data.len() {
                let len = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
                let kind = &data[at + 4..at + 8];
                assert!(
                    ![&b"tEXt"[..], b"iTXt", b"zTXt", b"eXIf", b"tIME"].contains(&kind),
                    "{src} carries metadata"
                );
                at += 12 + len;
            }
            assert_eq!(at, data.len(), "{src} has bytes after its last chunk");
        }
    }

    /// With the web client built, every icon the embedded manifest and
    /// index.html name is served as a PNG. The list comes from the bundle
    /// itself, so a `web/dist` built before #103 checks only what it holds.
    #[cfg(perch_web)]
    #[test]
    fn home_screen_icons_are_served() {
        let dir = tempfile::tempdir().unwrap();
        let remote = Remote::open(
            &crate::config::ServerConfig::default(),
            &dir.path().join("devices.toml"),
        )
        .unwrap();
        remote
            .set_listener(Some(("127.0.0.1:7878".parse().unwrap(), None)))
            .unwrap();
        let get = |path: &str| {
            let head = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:7878\r\n\r\n");
            String::from_utf8_lossy(&respond(&head, &remote)).into_owned()
        };
        let Some(manifest) = Bundle::get("manifest.webmanifest") else {
            return; // a web/dist from before the manifest existed
        };
        let manifest: serde_json::Value = serde_json::from_slice(&manifest.data).unwrap();
        let mut pngs: Vec<String> = manifest["icons"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|icon| icon["type"] == "image/png")
            .map(|icon| icon["src"].as_str().unwrap().to_owned())
            .collect();
        let index = Bundle::get("index.html").unwrap();
        if std::str::from_utf8(&index.data)
            .unwrap()
            .contains(r#"href="/apple-touch-icon.png""#)
        {
            pngs.push("/apple-touch-icon.png".into());
        }
        for path in pngs {
            let response = get(&path);
            assert!(
                response.starts_with("HTTP/1.1 200"),
                "{path}: {response:.80}"
            );
            assert!(response.contains("Content-Type: image/png"), "{path}");
        }
        let response = get("/manifest.webmanifest");
        assert!(response.contains("Content-Type: application/manifest+json"));
    }

    #[test]
    fn index_is_always_embedded() {
        let index = Bundle::get("index.html").expect("index.html embedded");
        assert!(std::str::from_utf8(&index.data).unwrap().contains("perch"));
    }
}

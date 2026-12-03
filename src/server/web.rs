//! The web client, embedded at build time and served on the TCP listener.
//!
//! Static GETs need no credentials, so the pairing page can load, and the
//! bundle holds nothing secret. They get the same `Host` and `Origin` checks as
//! the upgrade, the pre-auth deadlines and a strict CSP.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

use rust_embed::RustEmbed;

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
const PEEK_POLL: Duration = Duration::from_millis(5);

/// What the next request on a TCP connection is, judged from its head.
pub enum Peeked {
    /// The peer closed (or the gate shut the connection) before a full head.
    Closed,
    /// A plain HTTP request whose head is this many bytes long.
    Static(usize),
    /// A WebSocket upgrade, or a head the handshake should judge.
    Upgrade,
}

/// Peek at the request head without consuming it, so an upgrade still reaches
/// the WebSocket handshake untouched. The connection's gate bounds the wait:
/// it shuts the socket at the head deadline, and peek then returns 0.
pub fn peek(stream: &TcpStream, deadline: Duration) -> io::Result<Peeked> {
    let mut buf = vec![0u8; MAX_HEAD];
    let start = Instant::now();
    let mut seen = 0;
    loop {
        let n = stream.peek(&mut buf)?;
        if n == 0 {
            return Ok(Peeked::Closed);
        }
        if let Some(end) = find_head_end(&buf[..n]) {
            let head = String::from_utf8_lossy(&buf[..end]);
            let upgrade = head
                .split("\r\n")
                .skip(1)
                .filter_map(|line| line.split_once(':'))
                .any(|(name, _)| name.trim().eq_ignore_ascii_case("upgrade"));
            return Ok(if upgrade {
                Peeked::Upgrade
            } else {
                Peeked::Static(end)
            });
        }
        if n == MAX_HEAD {
            return Ok(Peeked::Upgrade);
        }
        if start.elapsed() >= deadline {
            return Ok(Peeked::Closed);
        }
        // Peek returns at once while bytes are waiting: back off until more
        // of the head arrives.
        if n == seen {
            thread::sleep(PEEK_POLL);
        }
        seen = n;
    }
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|at| at + 4)
}

/// Serve one static request whose head is `len` bytes, then close.
pub fn serve(mut stream: &TcpStream, remote: &Remote, len: usize) -> io::Result<()> {
    let mut raw = vec![0u8; len];
    stream.read_exact(&mut raw)?;
    let head = String::from_utf8_lossy(&raw);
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

/// The page may load its own scripts and styles and open a WebSocket to its
/// own host, nothing else. xterm.js writes `<style>` elements at runtime, so
/// styles (never scripts) may be inline. `host` has passed the allowlist.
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
    format!(
        "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
         img-src 'self' data:; font-src 'self'; connect-src 'self'{sockets}; \
         manifest-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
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
    use super::*;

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

    #[test]
    fn index_is_always_embedded() {
        let index = Bundle::get("index.html").expect("index.html embedded");
        assert!(std::str::from_utf8(&index.data).unwrap().contains("perch"));
    }
}

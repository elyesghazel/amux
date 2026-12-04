use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread;

use super::*;
use crate::config::ServerConfig;

const HOST: &str = "127.0.0.1:7878";

fn remote() -> (Remote, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let remote = Remote::open(&ServerConfig::default(), &dir.path().join("devices.toml")).unwrap();
    remote
        .set_listener(Some((HOST.parse::<SocketAddr>().unwrap(), None)))
        .unwrap();
    (remote, dir)
}

/// A dev server: answers each connection with `answer(request head)` and
/// records the heads it got.
fn upstream(
    answer: impl Fn(&str) -> String + Send + Sync + 'static,
) -> (u16, std::sync::mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (send, heads) = std::sync::mpsc::channel();
    let answer = std::sync::Arc::new(answer);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let send = send.clone();
            let answer = std::sync::Arc::clone(&answer);
            thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    head.push_str(&line);
                    if line == "\r\n" {
                        break;
                    }
                }
                let _ = send.send(head.clone());
                let mut stream = stream;
                let _ = stream.write_all(answer(&head).as_bytes());
            });
        }
    });
    (port, heads)
}

const CAP: &str = "abcDEF123_-";

/// Send `request` through the proxy; the raw response.
fn proxy(remote: &Remote, ports: &Ports, request: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    let (server, _) = listener.accept().unwrap();
    let lookup = |cap: &str| (cap == CAP).then_some((7, std::process::id()));
    serve(&server, request.as_bytes(), remote, ports, &lookup).unwrap();
    drop(server);
    let mut out = String::new();
    client.read_to_string(&mut out).unwrap();
    out
}

fn get(path: &str) -> String {
    format!(
        "GET {path} HTTP/1.1\r\nHost: {HOST}\r\nCookie: __Host-perch=secret\r\nOrigin: null\r\nReferer: http://{HOST}{path}\r\nAccept: */*\r\n\r\n"
    )
}

#[test]
fn targets_need_a_cap_a_port_and_a_path() {
    assert_eq!(
        parse_target("/port/abc/5173/src/main.ts?x=1"),
        Some(Target {
            cap: "abc",
            port: 5173,
            rest: "/src/main.ts?x=1"
        })
    );
    assert_eq!(
        parse_target("/port/abc/5173"),
        Some(Target {
            cap: "abc",
            port: 5173,
            rest: ""
        })
    );
    for bad in [
        "/port//5173/",
        "/port/abc/0/",
        "/port/abc/05173/",
        "/port/abc/65536/",
        "/port/abc/5173x/",
        "/port/a.c/5173/",
        "/port/abc",
        "/files/1",
    ] {
        assert_eq!(parse_target(bad), None, "{bad}");
    }
    assert!(handles(b"GET /port/x/1/ HTTP/1.1"));
    assert!(!handles(b"GET /portal HTTP/1.1"));
}

#[test]
fn listen_tables_and_loopback_targets() {
    let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   \
                 0: 0100007F:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 4242 1\n   \
                 1: 0100007F:1436 0100007F:A1B2 01 00000000:00000000 00:00000000 00000000  1000        0 4243 1\n";
    if cfg!(target_endian = "little") {
        let found = listeners(table);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0], ("127.0.0.1:5173".parse().unwrap(), 1000, 4242));
    }
    let local = |text: &str| connect_addr(text.parse().unwrap());
    assert_eq!(local("0.0.0.0:80"), Some("127.0.0.1:80".parse().unwrap()));
    assert_eq!(local("[::]:80"), Some("[::1]:80".parse().unwrap()));
    assert_eq!(
        local("[::ffff:127.0.0.1]:80"),
        Some("127.0.0.1:80".parse().unwrap())
    );
    assert_eq!(local("10.0.0.2:80"), None);
    assert_eq!(local("[fd7a::1]:80"), None);
}

#[test]
fn finds_ports_this_process_listens_on_and_not_others() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let found = listening(std::process::id());
    assert!(found.iter().any(|l| l.port == port), "{found:?}");
    // pid 1 is not this user's process tree.
    assert!(!listening(1).iter().any(|l| l.port == port));
}

#[test]
fn redirects_stay_inside_the_preview() {
    let prefix = "/port/c/5173";
    assert_eq!(
        location("/about", prefix, Mode::Strip),
        "/port/c/5173/about"
    );
    assert_eq!(
        location("http://localhost:5173/x", prefix, Mode::Strip),
        "/port/c/5173/x"
    );
    assert_eq!(
        location("http://127.0.0.1:5173", prefix, Mode::Strip),
        "/port/c/5173/"
    );
    assert_eq!(
        location("/port/c/5173/x", prefix, Mode::Strip),
        "/port/c/5173/x"
    );
    assert_eq!(
        location("/port/c/5173/x", prefix, Mode::Keep),
        "/port/c/5173/x"
    );
    assert_eq!(
        location("https://example.com/", prefix, Mode::Strip),
        "https://example.com/"
    );
    assert_eq!(
        location("//evil.example/", prefix, Mode::Strip),
        "//evil.example/"
    );
    assert_eq!(location("next", prefix, Mode::Strip), "next");
}

#[test]
fn responses_get_the_sandbox_and_lose_cookies_and_smuggled_headers() {
    let response = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: __Host-perch=x; Path=/; Secure\r\n\
                     X-A: 1\nSet-Cookie: smuggled=1\r\nClear-Site-Data: \"*\"\r\n folded: yes\r\n\
                     Access-Control-Allow-Origin: http://localhost\r\nX-Bad: a\x0bb\r\n\r\n";
    let out =
        String::from_utf8(rewrite_response(response, "/port/c/1", Mode::Strip, false)).unwrap();
    let lower = out.to_ascii_lowercase();
    assert!(out.starts_with("HTTP/1.1 200 OK\r\n"));
    assert!(!lower.contains("set-cookie"), "{out}");
    assert!(!lower.contains("clear-site-data"), "{out}");
    assert!(!lower.contains("folded"), "{out}");
    assert!(!lower.contains("x-bad"), "{out}");
    assert!(!out.contains("X-A"), "unknown headers stay out: {out}");
    assert!(out.contains(&format!("Content-Security-Policy: sandbox {SANDBOX}\r\n")));
    assert!(!SANDBOX.contains("same-origin") && !SANDBOX.contains("top-navigation"));
    assert!(out.contains("Access-Control-Allow-Origin: *\r\n"));
    assert_eq!(lower.matches("access-control-allow-origin").count(), 1);
    assert!(out.contains("Referrer-Policy: no-referrer\r\n"));
    assert!(out.ends_with("Connection: close\r\n\r\n"));
    // A status line hiding a header is replaced.
    let out = rewrite_response(
        b"HTTP/1.1 200 OK\x0bSet-Cookie: a=b\r\n\r\n",
        "/p",
        Mode::Strip,
        false,
    );
    assert!(
        String::from_utf8(out)
            .unwrap()
            .starts_with("HTTP/1.1 502 Bad Gateway\r\n")
    );
}

#[test]
fn proxies_a_listening_port_without_perch_credentials() {
    let (remote, _dir) = remote();
    let ports = Ports::default();
    let (port, heads) = upstream(|_| {
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: a=b\r\n\r\n<p>hello</p>".into()
    });
    let out = proxy(
        &remote,
        &ports,
        &get(&format!("/port/{CAP}/{port}/index.html?x=1")),
    );
    assert!(out.starts_with("HTTP/1.1 200 OK"), "{out}");
    assert!(out.ends_with("<p>hello</p>"), "{out}");
    assert!(out.contains("Content-Security-Policy: sandbox "));
    assert!(!out.to_ascii_lowercase().contains("set-cookie"));
    let head = heads.recv().unwrap();
    assert!(
        head.starts_with("GET /index.html?x=1 HTTP/1.1\r\n"),
        "{head}"
    );
    assert!(
        head.contains(&format!("Host: localhost:{port}\r\n")),
        "{head}"
    );
    assert!(head.contains("Connection: close\r\n"));
    assert!(head.contains("Accept: */*\r\n"));
    for gone in ["cookie", "secret", "origin", "referer", CAP] {
        assert!(
            !head
                .to_ascii_lowercase()
                .contains(&gone.to_ascii_lowercase()),
            "{gone} in {head}"
        );
    }
}

#[test]
fn a_server_started_with_the_base_path_gets_it() {
    let (remote, _dir) = remote();
    let ports = Ports::default();
    let base = format!("/port/{CAP}/");
    let (port, heads) = upstream(move |head| {
        let path = head.split(' ').nth(1).unwrap().to_owned();
        if path.starts_with(&base) {
            format!("HTTP/1.1 200 OK\r\n\r\nserved {path}")
        } else if path == "/" {
            format!("HTTP/1.1 302 Found\r\nLocation: {base}\r\n\r\n")
        } else {
            "HTTP/1.1 404 Not Found\r\n\r\n".into()
        }
    });
    let out = proxy(
        &remote,
        &ports,
        &get(&format!("/port/{CAP}/{port}/src/main.ts")),
    );
    assert!(
        out.ends_with(&format!("served /port/{CAP}/{port}/src/main.ts")),
        "{out}"
    );
    assert_eq!(
        heads.recv().unwrap().split(' ').nth(1),
        Some("/src/main.ts")
    );
    heads.recv().unwrap();
    // Now known: one request.
    let out = proxy(&remote, &ports, &get(&format!("/port/{CAP}/{port}/a.js")));
    assert!(
        out.ends_with(&format!("served /port/{CAP}/{port}/a.js")),
        "{out}"
    );
    assert_eq!(
        heads.recv().unwrap().split(' ').nth(1).map(str::to_owned),
        Some(format!("/port/{CAP}/{port}/a.js"))
    );
    assert!(heads.try_recv().is_err());
}

#[test]
fn refuses_unknown_caps_hosts_and_ports_outside_the_pane() {
    let (remote, _dir) = remote();
    let ports = Ports::default();
    let (port, _heads) = upstream(|_| "HTTP/1.1 200 OK\r\n\r\nx".into());
    let out = proxy(&remote, &ports, &get(&format!("/port/wrong/{port}/")));
    assert!(out.starts_with("HTTP/1.1 404"), "{out}");
    let out = proxy(
        &remote,
        &ports,
        &format!("GET /port/{CAP}/{port}/ HTTP/1.1\r\nHost: evil.example\r\n\r\n"),
    );
    assert!(out.starts_with("HTTP/1.1 403"), "{out}");
    // Nothing in the pane listens there.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let free = closed.local_addr().unwrap().port();
    drop(closed);
    let out = proxy(&remote, &ports, &get(&format!("/port/{CAP}/{free}/")));
    assert!(out.starts_with("HTTP/1.1 502"), "{out}");
    // A bare port gets its trailing slash.
    let out = proxy(&remote, &ports, &get(&format!("/port/{CAP}/{port}?q=1")));
    assert!(out.starts_with("HTTP/1.1 308"), "{out}");
    assert!(
        out.contains(&format!("Location: /port/{CAP}/{port}/?q=1\r\n")),
        "{out}"
    );
}

#[test]
fn websocket_upgrades_are_tunnelled() {
    let (remote, _dir) = remote();
    let ports = Ports::default();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            head.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let mut stream = stream;
        stream
            .write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: abc\r\n\r\n")
            .unwrap();
        let mut ping = [0u8; 4];
        reader.read_exact(&mut ping).unwrap();
        stream.write_all(b"pong").unwrap();
        head
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (proxied, _) = listener.accept().unwrap();
    let request = format!(
        "GET /port/{CAP}/{port}/?token=t HTTP/1.1\r\nHost: {HOST}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nOrigin: null\r\nSec-WebSocket-Key: k\r\n\r\n"
    );
    let ports = std::sync::Arc::new(ports);
    let remote = std::sync::Arc::new(remote);
    let proxy = {
        let (ports, remote) = (
            std::sync::Arc::clone(&ports),
            std::sync::Arc::clone(&remote),
        );
        thread::spawn(move || {
            let lookup = |cap: &str| (cap == CAP).then_some((7, std::process::id()));
            serve(&proxied, request.as_bytes(), &remote, &ports, &lookup).unwrap();
        })
    };
    let mut reader = BufReader::new(client.try_clone().unwrap());
    let mut status = String::new();
    reader.read_line(&mut status).unwrap();
    assert!(status.starts_with("HTTP/1.1 101"), "{status}");
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(
            !line
                .to_ascii_lowercase()
                .starts_with("content-security-policy")
        );
        if line == "\r\n" {
            break;
        }
    }
    client.write_all(b"ping").unwrap();
    let mut pong = [0u8; 4];
    reader.read_exact(&mut pong).unwrap();
    assert_eq!(&pong, b"pong");
    let head = server.join().unwrap();
    assert!(head.starts_with("GET /?token=t HTTP/1.1\r\n"), "{head}");
    assert!(
        head.contains(&format!("Origin: http://localhost:{port}\r\n")),
        "{head}"
    );
    assert!(head.contains("Upgrade: websocket\r\n"));
    drop(client);
    proxy.join().unwrap();
}

#[test]
fn interim_responses_are_dropped_so_the_final_head_is_rewritten() {
    let (remote, _dir) = remote();
    let ports = Ports::default();
    let (port, _heads) = upstream(|_| {
        "HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\nHTTP/1.1 100 Continue\r\n\r\n\
         HTTP/1.1 200 OK\r\nSet-Cookie: perch=x; Path=/\r\nNEL: {}\r\nReport-To: {}\r\n\
         Service-Worker-Allowed: /\r\nContent-Type: text/html\r\n\r\nbody"
            .into()
    });
    let out = proxy(&remote, &ports, &get(&format!("/port/{CAP}/{port}/")));
    assert!(out.starts_with("HTTP/1.1 200 OK\r\n"), "{out}");
    assert!(
        !out.contains("103") && !out.contains("100 Continue"),
        "{out}"
    );
    let lower = out.to_ascii_lowercase();
    for gone in [
        "set-cookie",
        "nel:",
        "report-to",
        "service-worker-allowed",
        "link:",
    ] {
        assert!(!lower.contains(gone), "{gone}: {out}");
    }
    assert!(out.contains("Content-Security-Policy: sandbox "));
    assert!(out.ends_with("\r\n\r\nbody"), "{out}");
}

#[test]
fn a_head_ending_in_bare_lfs_is_still_rewritten() {
    let (remote, _dir) = remote();
    let ports = Ports::default();
    let (port, _heads) = upstream(|_| {
        "HTTP/1.1 200 OK\nSet-Cookie: a=b\nContent-Type: text/html\n\n<p>x</p>\r\n\r\n".into()
    });
    let out = proxy(&remote, &ports, &get(&format!("/port/{CAP}/{port}/")));
    assert!(!out.to_ascii_lowercase().contains("set-cookie"), "{out}");
    assert!(out.contains("Content-Security-Policy: sandbox "), "{out}");
    assert!(out.contains("<p>x</p>"), "{out}");
}

#[test]
fn requests_that_could_smuggle_upstream_are_refused() {
    let (remote, _dir) = remote();
    let ports = Ports::default();
    let (port, heads) = upstream(|_| "HTTP/1.1 200 OK\r\n\r\nx".into());
    for request in [
        format!("GET /port/{CAP}/{port}/a\nX: y HTTP/1.1\r\nHost: {HOST}\r\n\r\n"),
        format!(
            "GET /port/{CAP}/{port}/ HTTP/1.1\r\nHost: {HOST}\r\nUpgrade: websocket\nX-Evil: 1\r\n\r\n"
        ),
        format!(
            "POST /port/{CAP}/{port}/ HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n"
        ),
        format!("G\x01T /port/{CAP}/{port}/ HTTP/1.1\r\nHost: {HOST}\r\n\r\n"),
    ] {
        let out = proxy(&remote, &ports, &request);
        assert!(out.starts_with("HTTP/1.1 400"), "{request:?}: {out}");
    }
    assert!(heads.try_recv().is_err());
}

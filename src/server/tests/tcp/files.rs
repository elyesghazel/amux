//! File transfer (#28) end to end: a daemon, a fake agent and raw HTTP.

use std::path::PathBuf;

use super::*;
use crate::server::agent_panes::tests::{fake_preset, scratch};
use crate::server::listen::PRE_AUTH_DEADLINE;

struct Setup {
    daemon: TestDaemon,
    dir: PathBuf,
    pane: u64,
    authority: String,
    token: String,
}

/// A daemon with the TCP listener, a fake agent pane in a fresh folder and a
/// paired full-scope device.
fn setup() -> Setup {
    let dir = std::fs::canonicalize(scratch("files")).unwrap();
    let work = dir.join("work");
    std::fs::create_dir(&work).unwrap();
    let preset = fake_preset(&dir.join("fake.log"));
    let daemon = TestDaemon::start_inner(
        |_| {
            let mut cfg = Config::default();
            cfg.server.exit_when_empty = false;
            cfg.server.listen = Some("127.0.0.1:0".into());
            cfg.server.max_upload_mb = 1;
            cfg.server.max_download_mb = 1;
            cfg.presets.push(preset);
            cfg
        },
        true,
    );
    let reply =
        daemon.legacy(&json!({"op": "spawn", "preset": "fake-agent", "cwd": work}).to_string());
    let pane = reply["pane"]["id"].as_u64().expect("an agent pane");
    let (token, authority) = pair(&daemon, "phone", "full");
    Setup {
        daemon,
        dir: work,
        pane,
        authority,
        token,
    }
}

impl Setup {
    fn put_head(&self, query: &str, extra: &str, length: usize) -> String {
        format!(
            "PUT /files/{}?{query} HTTP/1.1\r\nHost: {}\r\n{extra}Content-Length: {length}\r\n\r\n",
            self.pane, self.authority
        )
    }

    fn put(&self, query: &str, extra: &str, body: &str) -> (u16, Value, String) {
        let request = self.put_head(query, extra, body.len()) + body;
        parsed(http(&self.authority, &request))
    }

    fn fetch(&self, method: &str, path: &str, extra: &str) -> (u16, String) {
        get(
            &self.authority,
            method,
            &format!("/files/{}?path={path}", self.pane),
            &self.authority,
            extra,
        )
    }

    fn uploads(&self) -> PathBuf {
        let root = self.dir.join(".perch-uploads");
        std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.is_dir())
            .unwrap_or(root)
    }

    /// Names of the uploaded files, partial ones included.
    fn uploaded(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.uploads())
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn wait_uploaded(&self, count: usize) -> Vec<String> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let names = self.uploaded();
            if names.len() == count {
                return names;
            }
            assert!(Instant::now() < deadline, "uploads are {names:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Send a head and part of the body; the connection stays open.
    fn begin(&self, name: &str, length: usize, part: &str) -> TcpStream {
        let mut stream = TcpStream::connect(&self.authority).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        let head = self.put_head(&format!("name={name}"), &bearer(&self.token), length);
        stream.write_all((head + part).as_bytes()).unwrap();
        stream
    }
}

fn parsed((status, response): (u16, String)) -> (u16, Value, String) {
    // A "100 Continue" or the like is not the answer.
    let body = response
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str(body).ok())
        .unwrap_or(Value::Null);
    (status, body, response)
}

fn answer(stream: &mut TcpStream) -> String {
    let mut response = Vec::new();
    // A reset after the answer still leaves what was read.
    let _ = stream.read_to_end(&mut response);
    String::from_utf8_lossy(&response).into_owned()
}

#[test]
fn a_full_device_uploads_and_downloads_as_an_attachment() {
    let s = setup();
    let page = "<script>alert(1)</script>";
    let (status, reply, response) =
        s.put("name=..%2F..%2Fpage%20one.html", &bearer(&s.token), page);
    assert_eq!(status, 200, "{response}");
    let path = PathBuf::from(reply["path"].as_str().unwrap());
    assert_eq!(path, s.uploads().join("page_one.html"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), page);
    assert_eq!(reply["bytes"], page.len());

    let relative = path.strip_prefix(&s.dir).unwrap().display().to_string();
    let (status, response) = s.fetch("GET", &relative, &bearer(&s.token));
    assert_eq!(status, 200, "{response}");
    assert_eq!(response.split_once("\r\n\r\n").unwrap().1, page);
    assert_eq!(
        header(&response, "content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(
        header(&response, "content-disposition"),
        Some("attachment; filename=\"page_one.html\"; filename*=UTF-8''page_one.html")
    );
    assert_eq!(header(&response, "x-content-type-options"), Some("nosniff"));
    assert_eq!(
        header(&response, "content-security-policy"),
        Some("default-src 'none'; sandbox; frame-ancestors 'none'")
    );
    assert_eq!(
        header(&response, "cross-origin-resource-policy"),
        Some("same-origin")
    );
    assert_eq!(header(&response, "cache-control"), Some("no-store"));

    let (status, response) = s.fetch("HEAD", &relative, &bearer(&s.token));
    assert_eq!(status, 200);
    assert_eq!(
        header(&response, "content-length"),
        Some(page.len().to_string().as_str())
    );
    assert_eq!(response.split_once("\r\n\r\n").unwrap().1, "");

    // The tag stays while the file does and changes when it is written (#37).
    let tag = header(&response, "etag").unwrap().to_owned();
    assert!(tag.starts_with('"') && tag.ends_with('"'), "{tag}");
    let (_, again) = s.fetch("HEAD", &relative, &bearer(&s.token));
    assert_eq!(header(&again, "etag"), Some(tag.as_str()));
    std::fs::write(&path, "<p>two</p>").unwrap();
    let (_, changed) = s.fetch("HEAD", &relative, &bearer(&s.token));
    assert_ne!(header(&changed, "etag"), Some(tag.as_str()));

    // The app's own policy is what it was.
    let (_, app) = get(&s.authority, "GET", "/", &s.authority, "");
    let csp = header(&app, "content-security-policy").unwrap();
    assert!(
        csp.starts_with("default-src 'none'; script-src 'self';"),
        "{csp}"
    );
}

#[test]
fn transfers_need_a_full_device_on_an_allowed_host() {
    let s = setup();
    std::fs::write(s.dir.join("out.txt"), "out").unwrap();
    let (viewer, _) = pair(&s.daemon, "viewer", "view");
    for (extra, status, why) in [
        (String::new(), 401, "token"),
        (bearer("A".repeat(43).as_str()), 401, "token"),
        (bearer(&viewer), 403, "view-only"),
    ] {
        let (got, _, response) = s.put("name=a", &extra, "x");
        assert_eq!(got, status, "{response}");
        assert!(response.contains(why), "{response}");
        for method in ["GET", "HEAD"] {
            let (got, response) = s.fetch(method, "out.txt", &extra);
            assert_eq!(got, status, "{method}: {response}");
            assert!(!response.ends_with("out"), "{response}");
        }
    }
    // Never a token from the query string.
    let (status, _, response) = s.put(&format!("name=a&token={}", s.token), "", "x");
    assert_eq!(status, 401, "{response}");
    let (status, response) = get(
        &s.authority,
        "GET",
        &format!("/files/{}?path=out.txt", s.pane),
        "evil.test",
        &bearer(&s.token),
    );
    assert_eq!(status, 403, "{response}");
    let evil = format!("{}Origin: https://evil.test\r\n", bearer(&s.token));
    assert_eq!(s.put("name=a", &evil, "x").0, 403);
    s.daemon.legacy(r#"{"op":"revoke","device":"phone"}"#);
    assert_eq!(s.put("name=a", &bearer(&s.token), "x").0, 401);
    assert!(s.uploaded().is_empty());
}

#[test]
fn a_cookie_writes_only_from_the_served_app() {
    let s = setup();
    let cookie = format!("Cookie: perch_token={}\r\n", s.token);
    let own = format!("{cookie}Origin: http://{}\r\n", s.authority);
    // Cookies are shared by every port of a host, and a form sends no Origin
    // we would accept.
    for extra in [
        cookie.clone(),
        format!("{cookie}Origin: http://127.0.0.1:1\r\n"),
        format!("{own}Sec-Fetch-Site: same-site\r\n"),
        format!("{own}Sec-Fetch-Site: cross-site\r\n"),
    ] {
        let (status, _, response) = s.put("name=a", &extra, "x");
        assert_eq!(status, 403, "{extra}: {response}");
    }
    assert!(s.uploaded().is_empty());
    let (status, _, response) = s.put(
        "name=a",
        &format!("{own}Sec-Fetch-Site: same-origin\r\n"),
        "x",
    );
    assert_eq!(status, 200, "{response}");

    // A download link sends no Origin.
    let path = format!("{}/a", s.uploads().strip_prefix(&s.dir).unwrap().display());
    assert_eq!(s.fetch("GET", &path, &cookie).0, 200);
    let cross = format!("{cookie}Sec-Fetch-Site: same-site\r\n");
    assert_eq!(s.fetch("GET", &path, &cross).0, 403);
}

#[test]
fn bad_requests_write_nothing() {
    let s = setup();
    let auth = bearer(&s.token);
    let limit = 1024 * 1024;
    let big = "x".repeat(limit + 1);
    let (status, reply, _) = s.put("name=big", &auth, &big);
    assert_eq!(status, 413, "{reply}");
    assert!(
        reply["error"].as_str().unwrap().contains("1 MiB"),
        "{reply}"
    );
    // Refused on the declared length, before any of it arrives.
    let mut early = s.begin("huge", 1 << 40, "");
    assert!(answer(&mut early).starts_with("HTTP/1.1 413"));

    let chunked = format!("{auth}Transfer-Encoding: chunked\r\n");
    assert_eq!(s.put("name=a", &chunked, "x").0, 400);
    let request = format!(
        "PUT /files/{}?name=a HTTP/1.1\r\nHost: {}\r\n{auth}\r\n",
        s.pane, s.authority
    );
    assert_eq!(http(&s.authority, &request).0, 411);
    let twice = format!("{auth}Content-Length: 1\r\n");
    assert_eq!(s.put("name=a", &twice, "x").0, 400);
    for query in ["", "name=a&dest=%2Fetc", "name=a&exists=yes", "name=a&x=1"] {
        assert_eq!(s.put(query, &auth, "x").0, 400, "{query}");
    }
    for path in [
        "..%2Ffake.log",
        "%2Fetc%2Fhostname",
        "a%2F..%2F..%2Ffake.log",
    ] {
        assert_eq!(s.fetch("GET", path, &auth).0, 400, "{path}");
    }
    std::os::unix::fs::symlink("../fake.log", s.dir.join("link")).unwrap();
    assert_eq!(s.fetch("GET", "link", &auth).0, 403);
    std::fs::write(s.dir.join("large"), &big).unwrap();
    assert_eq!(s.fetch("GET", "large", &auth).0, 413);
    let request = format!(
        "GET /files/999?path=large HTTP/1.1\r\nHost: {}\r\n{auth}\r\n",
        s.authority
    );
    assert_eq!(http(&s.authority, &request).0, 404);
    assert!(s.uploaded().is_empty());

    // The same name again only replaces on request.
    assert_eq!(s.put("name=a", &auth, "one").0, 200);
    let (status, reply, _) = s.put("name=a", &auth, "two");
    assert_eq!((status, reply["exists"].as_bool()), (409, Some(true)));
    assert_eq!(
        std::fs::read_to_string(s.uploads().join("a")).unwrap(),
        "one"
    );
    let (status, reply, _) = s.put("name=a&exists=rename", &auth, "two");
    assert_eq!((status, reply["name"].as_str()), (200, Some("a-2")));
    assert_eq!(s.put("name=a&exists=replace", &auth, "three").0, 200);
    assert_eq!(
        std::fs::read_to_string(s.uploads().join("a")).unwrap(),
        "three"
    );
    // Into the folder itself on request.
    let (status, reply, _) = s.put("name=notes&dest=folder", &auth, "n");
    assert_eq!(status, 200, "{reply}");
    assert_eq!(
        reply["path"].as_str().unwrap(),
        s.dir.join("notes").display().to_string()
    );
}

#[test]
fn an_interrupted_upload_leaves_no_partial_file() {
    let s = setup();
    // The client goes away.
    let gone = s.begin("gone", 1000, "only a little");
    s.wait_uploaded(1);
    gone.shutdown(Shutdown::Write).unwrap();
    s.wait_uploaded(0);
    // The client stalls.
    let mut stalled = s.begin("stalled", 1000, "only a little");
    s.wait_uploaded(1);
    let response = answer(&mut stalled);
    assert!(response.contains("stalled"), "{response}");
    s.wait_uploaded(0);
    // The device is revoked mid-way.
    let mut revoked = s.begin("revoked", 1000, "only a little");
    s.wait_uploaded(1);
    s.daemon.legacy(r#"{"op":"revoke","device":"phone"}"#);
    let response = answer(&mut revoked);
    assert!(response.contains("revoked"), "{response}");
    s.wait_uploaded(0);
}

#[test]
fn only_authenticated_transfers_outlive_the_pre_auth_deadline() {
    let s = setup();
    // No token: refused at once, and not kept open however long the body is.
    let started = Instant::now();
    let mut stranger = TcpStream::connect(&s.authority).unwrap();
    stranger.set_read_timeout(Some(TIMEOUT)).unwrap();
    stranger
        .write_all(s.put_head("name=a", "", 1 << 30).as_bytes())
        .unwrap();
    assert!(answer(&mut stranger).starts_with("HTTP/1.1 401"));
    assert!(started.elapsed() < PRE_AUTH_DEADLINE);

    // A slow upload with a token takes longer than a stranger may stay.
    let parts = 12;
    let mut slow = s.begin("slow", parts, "");
    for _ in 0..parts {
        thread::sleep(PRE_AUTH_DEADLINE / 10);
        slow.write_all(b"x").unwrap();
    }
    let response = answer(&mut slow);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert_eq!(
        std::fs::read_to_string(s.uploads().join("slow")).unwrap(),
        "x".repeat(parts)
    );
}

#[test]
fn one_device_runs_only_so_many_transfers() {
    use crate::server::files::MAX_DEVICE_TRANSFERS;

    let s = setup();
    let held: Vec<TcpStream> = (0..MAX_DEVICE_TRANSFERS)
        .map(|i| s.begin(&format!("held{i}"), 1000, "x"))
        .collect();
    s.wait_uploaded(MAX_DEVICE_TRANSFERS);
    let (status, reply, _) = s.put("name=more", &bearer(&s.token), "x");
    assert_eq!(status, 503, "{reply}");
    drop(held);
    s.wait_uploaded(0);
    // The slots come back.
    let deadline = Instant::now() + TIMEOUT;
    while s.put("name=more", &bearer(&s.token), "x").0 != 200 {
        assert!(Instant::now() < deadline, "no slot came back");
        thread::sleep(Duration::from_millis(20));
    }
}

/// A file request over the Unix socket, one line per argument pair.
const PUT_PY: &str = r#"import socket, sys
s = socket.socket(socket.AF_UNIX)
s.connect(sys.argv[1])
s.sendall(("PUT /files/%s?name=inside HTTP/1.1\r\nHost: perch\r\nContent-Length: 1\r\n\r\nx" % sys.argv[3]).encode())
data = b""
while chunk := s.recv(4096):
    data += chunk
with open(sys.argv[2], "w") as out:
    out.write(data.decode() + "\nend\n")
"#;

#[test]
fn the_unix_socket_serves_files_to_the_user_but_not_to_panes() {
    let s = setup();
    let socket = &s.daemon.socket;
    let dir = socket.parent().unwrap();
    let script = dir.join("put.py");
    let out = dir.join("put.out");
    std::fs::write(&script, PUT_PY).unwrap();

    // From outside any pane: the local user needs no token.
    let mut local = UnixStream::connect(socket).unwrap();
    local.set_read_timeout(Some(TIMEOUT)).unwrap();
    write!(
        local,
        "PUT /files/{}?name=local HTTP/1.1\r\nHost: perch\r\nContent-Length: 2\r\n\r\nhi",
        s.pane
    )
    .unwrap();
    let mut response = String::new();
    local.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert_eq!(s.uploaded(), ["local"]);

    if !cfg!(target_os = "linux") {
        return;
    }
    let command = format!(
        "sh -c 'python3 -I \"{}\" \"{}\" \"{}\" {}; exec sleep 30'",
        script.display(),
        socket.display(),
        out.display(),
        s.pane
    );
    s.daemon
        .legacy(&json!({"op": "spawn", "command": command}).to_string());
    let deadline = Instant::now() + TIMEOUT;
    let response = loop {
        if let Ok(text) = std::fs::read_to_string(&out)
            && text.ends_with("end\n")
        {
            break text;
        }
        assert!(Instant::now() < deadline, "pane did not finish");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    assert!(response.contains("inside a perch pane"), "{response}");
    assert_eq!(s.uploaded(), ["local"]);

    // A terminal pane has no folder for files.
    let reply = s.daemon.legacy(r#"{"op":"spawn","command":"sleep 30"}"#);
    let terminal = reply["pane"]["id"].as_u64().unwrap();
    let request = format!(
        "GET /files/{terminal}?path=a HTTP/1.1\r\nHost: {}\r\n{}\r\n",
        s.authority,
        bearer(&s.token)
    );
    let (status, response) = http(&s.authority, &request);
    assert_eq!(status, 404, "{response}");
    assert!(response.contains("not an agent pane"), "{response}");
}

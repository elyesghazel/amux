//! Dictation (#63) end to end: a daemon, a fake speech engine and raw HTTP.

use std::path::PathBuf;

use super::*;
use crate::server::agent_panes::tests::scratch;

/// Prints what it was given and a transcript. The first sample picks what else
/// it does, so one daemon covers every outcome.
const ENGINE: &str = r#"#!/bin/sh
log=$1
audio=$2
printf '%s\n' "$audio" "$(wc -c < "$audio")" "$3" "$4" "${PERCH_SOCKET:-none}" >> "$log"
case $(tail -c 2 "$audio") in
  bg) sleep 30 >/dev/null 2>&1 & echo $! >> "$log" ;;
  ff) echo "boom" >&2; exit 3 ;;
  zz) sleep 30 & echo $! >> "$log"; wait ;;
esac
echo " Make the arc thinner."
echo "[BLANK_AUDIO]"
echo " Then rerun the tests. "
"#;

struct Setup {
    daemon: TestDaemon,
    dir: PathBuf,
    log: PathBuf,
    authority: String,
    token: String,
}

fn setup() -> Setup {
    let dir = std::fs::canonicalize(scratch("dictation")).unwrap();
    let engine = dir.join("engine.sh");
    std::fs::write(&engine, ENGINE).unwrap();
    let log = dir.join("engine.log");
    let command = [
        "/bin/sh",
        engine.to_str().unwrap(),
        log.to_str().unwrap(),
        "{audio}",
        "{size}",
        "{language}",
    ]
    .map(str::to_owned)
    .to_vec();
    let daemon = TestDaemon::start_inner(
        |_| {
            let mut cfg = Config::default();
            cfg.server.exit_when_empty = false;
            cfg.server.listen = Some("127.0.0.1:0".into());
            cfg.dictation.command = command;
            cfg.dictation.max_seconds = 2;
            cfg
        },
        true,
    );
    let (token, authority) = pair(&daemon, "phone", "full");
    Setup {
        daemon,
        dir,
        log,
        authority,
        token,
    }
}

/// A canonical WAV of `samples`, as a string: every byte stays ASCII.
fn wav(samples: &str) -> Vec<u8> {
    let data = samples.len() as u32;
    let mut out = Vec::new();
    out.extend(b"RIFF");
    out.extend((data + 36).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(16_000u32.to_le_bytes());
    out.extend(32_000u32.to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(data.to_le_bytes());
    out.extend(samples.as_bytes());
    out
}

impl Setup {
    fn head(&self, query: &str, extra: &str, length: usize) -> String {
        format!(
            "PUT /dictate?{query} HTTP/1.1\r\nHost: {}\r\n{extra}Content-Length: {length}\r\n\r\n",
            self.authority
        )
    }

    fn send(&self, query: &str, extra: &str, body: &[u8]) -> TcpStream {
        let mut stream = TcpStream::connect(&self.authority).unwrap();
        stream.set_read_timeout(Some(TIMEOUT * 2)).unwrap();
        stream
            .write_all(self.head(query, extra, body.len()).as_bytes())
            .unwrap();
        // A refusal may close the connection before the body is through.
        let _ = stream.write_all(body);
        stream
    }

    fn put(&self, query: &str, extra: &str, body: &[u8]) -> (u16, Value) {
        reply(self.send(query, extra, body))
    }

    fn dictate(&self, samples: &str) -> (u16, Value) {
        self.put(
            "model=base&language=de",
            &bearer(&self.token),
            &wav(samples),
        )
    }

    fn log(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn wait_log(&self, lines: usize) -> Vec<String> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let log = self.log();
            if log.len() >= lines {
                return log;
            }
            assert!(Instant::now() < deadline, "engine log is {log:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Everything under the daemon's recording folder.
    fn kept(&self) -> Vec<PathBuf> {
        let root = self.daemon.socket.with_file_name("dictation-test");
        std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    fn wait_nothing_kept(&self) {
        let deadline = Instant::now() + TIMEOUT;
        while !self.kept().is_empty() {
            assert!(Instant::now() < deadline, "kept {:?}", self.kept());
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn reply(mut stream: TcpStream) -> (u16, Value) {
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let response = String::from_utf8_lossy(&response).into_owned();
    let status = response
        .split(' ')
        .nth(1)
        .and_then(|status| status.parse().ok())
        .unwrap_or_else(|| panic!("no status in {response:?}"));
    let body = response
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str(body).ok())
        .unwrap_or(Value::Null);
    (status, body)
}

/// Whether a process is still there and not merely waiting to be reaped.
fn running(pid: &str) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| !stat.rsplit(')').next().unwrap_or("").starts_with(" Z"))
}

fn wait_gone(pid: &str) {
    let deadline = Instant::now() + TIMEOUT;
    while running(pid) {
        assert!(Instant::now() < deadline, "process {pid} is still running");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_full_device_gets_text_back_and_nothing_is_kept() {
    let s = setup();
    let (status, response) = get(
        &s.authority,
        "GET",
        "/dictate",
        &s.authority,
        &bearer(&s.token),
    );
    assert_eq!(status, 200, "{response}");
    assert!(response.contains(r#""available":true"#), "{response}");
    assert!(response.contains(r#""max_seconds":2"#), "{response}");

    let (status, body) = s.dictate("abcd");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["text"], "Make the arc thinner. Then rerun the tests.");
    let log = s.log();
    assert!(log[0].ends_with("/audio.wav"), "{log:?}");
    assert_eq!(log[1..], ["48", "base", "de", "none"]);
    // Gone by the time the answer is there.
    assert!(!PathBuf::from(&log[0]).exists());
    assert!(s.kept().is_empty(), "{:?}", s.kept());
}

#[test]
fn only_a_full_scope_device_may_send_audio() {
    let s = setup();
    let audio = wav("abcd");
    let (view, _) = pair(&s.daemon, "tv", "view");
    for (extra, status) in [
        (String::new(), 401),
        (bearer("nonsense"), 401),
        (bearer(&view), 403),
        (
            format!("{}Origin: https://evil.test\r\n", bearer(&s.token)),
            403,
        ),
        // On the cookie alone a write names a served origin.
        (format!("Cookie: perch_token={}\r\n", s.token), 403),
    ] {
        let (got, body) = s.put("model=base", &extra, &audio);
        assert_eq!(got, status, "{extra:?}: {body}");
        let (got, response) = get(&s.authority, "GET", "/dictate", &s.authority, &extra);
        // A same-origin read on the cookie needs no `Origin`.
        let expected = if extra.starts_with("Cookie") {
            200
        } else {
            status
        };
        assert_eq!(got, expected, "{extra:?}: {response}");
    }
    let (status, _) = s.put(&format!("token={}", s.token), "", &audio);
    assert_eq!(status, 401);
    let (status, response) = get(
        &s.authority,
        "GET",
        "/dictate",
        "evil.test",
        &bearer(&s.token),
    );
    assert_eq!(status, 403, "{response}");
    let own = format!(
        "Cookie: perch_token={}\r\nOrigin: http://{}\r\nSec-Fetch-Site: same-origin\r\n",
        s.token, s.authority
    );
    assert_eq!(s.put("", &own, &audio).0, 200);
    s.daemon.legacy(r#"{"op":"revoke","device":"phone"}"#);
    assert_eq!(s.dictate("abcd").0, 401);
    assert_eq!(s.log().len(), 5, "only one run: {:?}", s.log());
}

#[test]
fn the_unix_socket_does_not_take_audio() {
    let s = setup();
    let mut local = UnixStream::connect(&s.daemon.socket).unwrap();
    local.set_read_timeout(Some(TIMEOUT)).unwrap();
    let audio = wav("abcd");
    let _ = local.write_all(s.head("", "", audio.len()).as_bytes());
    let _ = local.write_all(&audio);
    let mut response = String::new();
    let _ = local.read_to_string(&mut response);
    assert!(!response.contains("200"), "{response}");
    assert!(s.log().is_empty());
}

#[test]
fn size_format_and_choices_are_checked() {
    let s = setup();
    let auth = bearer(&s.token);
    // Two seconds at most, refused on the declared length.
    let long = "x".repeat(2 * 32_000 + 2);
    let (status, body) = s.dictate(&long);
    assert_eq!(status, 413, "{body}");
    assert_eq!(s.dictate(&"x".repeat(2 * 32_000)).0, 200);
    for query in [
        "model=huge",
        "model=..%2Fx",
        "language=fr",
        "language=",
        "extra=1",
        "model=base&model=base",
    ] {
        assert_eq!(s.put(query, &auth, &wav("abcd")).0, 400, "{query}");
    }
    let chunked = format!("{auth}Transfer-Encoding: chunked\r\n");
    assert_eq!(s.put("", &chunked, &wav("abcd")).0, 400);
    assert_eq!(s.put("", &auth, &wav("")).0, 400);
    let (status, body) = s.put("", &auth, &[b'x'; 100]);
    assert_eq!(status, 400, "{body}");
    assert!(body["error"].as_str().unwrap().contains("WAV"), "{body}");
    assert_eq!(s.log().len(), 5, "only the good one ran: {:?}", s.log());
    s.wait_nothing_kept();
}

#[test]
fn a_failing_engine_is_an_error_and_leaves_nothing() {
    let s = setup();
    let (status, body) = s.dictate("abff");
    assert_eq!(status, 502, "{body}");
    assert!(!body.to_string().contains("boom"), "{body}");
    s.wait_nothing_kept();
}

#[test]
fn what_a_finished_engine_leaves_in_its_group_is_killed() {
    let s = setup();
    let (status, body) = s.dictate("abbg");
    assert_eq!(status, 200, "{body}");
    let log = s.wait_log(6);
    wait_gone(&log[5]);
}

#[test]
fn cancelling_or_revoking_kills_the_engine_and_what_it_started() {
    let s = setup();
    let auth = bearer(&s.token);
    // The client goes away while the engine works.
    let stream = s.send("", &auth, &wav("abzz"));
    let log = s.wait_log(6);
    assert!(running(&log[5]));
    // One recording per device at a time.
    assert_eq!(s.dictate("abcd").0, 503);
    drop(stream);
    wait_gone(&log[5]);
    s.wait_nothing_kept();

    let stream = s.send("", &auth, &wav("abzz"));
    let log = s.wait_log(12);
    s.daemon.legacy(r#"{"op":"revoke","device":"phone"}"#);
    let (status, body) = reply(stream);
    assert_eq!(status, 400, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("revoked"),
        "{body}"
    );
    wait_gone(&log[11]);
    s.wait_nothing_kept();
}

#[test]
fn an_engine_that_takes_too_long_is_killed() {
    let s = setup();
    let stream = s.send("", &bearer(&s.token), &wav("abzz"));
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let (status, body) = reply(stream);
    assert_eq!(status, 504, "{body}");
    wait_gone(&s.log()[5]);
    s.wait_nothing_kept();
    assert!(s.dir.join("engine.log").exists());
}

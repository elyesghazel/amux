#![cfg(target_os = "linux")]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    fn start(binary: &Path, root: &Path, name: &str) -> Self {
        std::fs::create_dir(root).unwrap();
        let child = Command::new(binary)
            .args(["-L", name, "serve", "--local"])
            .env("XDG_RUNTIME_DIR", root)
            .env("XDG_STATE_HOME", root.join("state"))
            .env("PERCH_CONFIG_DIR", root.join("config"))
            .env("SHELL", "/bin/sh")
            .current_dir(root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self {
            child,
            socket: root.join(format!("perch/{name}.sock")),
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while UnixStream::connect(&daemon.socket).is_err() {
            assert!(Instant::now() < deadline, "daemon failed to start");
            std::thread::sleep(Duration::from_millis(10));
        }
        daemon
    }

    fn request(&self, value: Value) -> Value {
        let mut stream = UnixStream::connect(&self.socket).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        writeln!(stream, "{value}").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(mut stream) = UnixStream::connect(&self.socket) {
            let _ = writeln!(stream, r#"{{"op":"kill_server"}}"#);
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn history_export_refuses_panes_from_another_environment() {
    // SAFETY: getuid reads this process's uid without memory arguments.
    let runtime = PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }));
    let root = if runtime.is_dir() {
        tempfile::Builder::new()
            .prefix("perch-history-test-")
            .tempdir_in(runtime)
    } else {
        tempfile::tempdir()
    }
    .unwrap();
    // Different runtime directories, and a renamed source binary: a shared
    // environment variable, socket directory or executable name is not required.
    let binary = Path::new(env!("CARGO_BIN_EXE_perch"));
    let renamed = root.path().join("renamed-daemon");
    std::fs::copy(binary, &renamed).unwrap();
    let a = Daemon::start(&renamed, &root.path().join("a"), "source");
    let b = Daemon::start(binary, &root.path().join("b"), "target");
    assert_eq!(b.request(json!({"op": "history_export"}))["ok"], true);

    let script = root.path().join("pane.py");
    let result = root.path().join("result");
    std::fs::write(
        &script,
        r#"import socket, sys
with socket.socket(socket.AF_UNIX) as s:
    s.settimeout(4)
    s.connect(sys.argv[1])
    s.sendall(b'{"op":"history_export"}' + bytes([10]))
    reply = s.makefile().readline()
with open(sys.argv[2], "w") as out:
    out.write(reply)
"#,
    )
    .unwrap();
    let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    let command = format!(
        "python3 -I {} {} {} 2>&1; exec sleep 15",
        quote(&script),
        quote(&b.socket),
        quote(&result)
    );
    let spawned = a.request(json!({"op": "spawn", "command": command}));
    assert_eq!(spawned["ok"], true, "{spawned}");
    let deadline = Instant::now() + Duration::from_secs(5);
    let response: Value = loop {
        if let Ok(line) = std::fs::read_to_string(&result)
            && line.ends_with('\n')
        {
            break serde_json::from_str(&line).unwrap();
        }
        if Instant::now() >= deadline {
            let pane = &spawned["pane"]["id"];
            let output = a.request(json!({"op": "read", "pane": pane}));
            panic!("pane did not receive an answer: {output}");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(response["ok"], false, "{response}");
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("inside a perch pane"),
        "{response}"
    );
}

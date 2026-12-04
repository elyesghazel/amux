//! The `tailscale` CLI for remote access (#64). It always runs as an argument
//! list, never through a shell, with a time limit, and only ever touches the
//! one `tailscale serve` HTTPS port perch was told to use.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

const TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(5)
} else {
    Duration::from_secs(20)
};
/// Output kept from one run: `status --json` lists every peer.
const MAX_OUTPUT: u64 = 4 * 1024 * 1024;

pub const NOT_FOUND: &str = "tailscale not found on PATH: install Tailscale \
                             (https://tailscale.com/download) and log in, or set [server] \
                             tailscale = \"/path/to/tailscale\" in config.toml";

pub struct Tailscale {
    bin: PathBuf,
}

/// What `tailscale serve` does on one HTTPS port.
#[derive(Debug, PartialEq, Eq)]
pub enum Port {
    Free,
    /// Proxies `/` to exactly this target, nothing else on the port.
    Proxies(String),
    /// Something else (another handler, a TCP forward or Funnel).
    Taken,
}

impl Tailscale {
    /// `configured` (`[server] tailscale`), else `tailscale` on `PATH`.
    pub fn find(configured: Option<&Path>) -> Result<Self> {
        let bin = match configured {
            Some(path) => {
                if !executable(path) {
                    bail!(
                        "[server] tailscale = \"{}\" is not an executable file",
                        path.display()
                    );
                }
                path.to_path_buf()
            }
            None => std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths)
                .map(|dir| dir.join("tailscale"))
                .find(|path| path.is_absolute() && executable(path))
                .context(NOT_FOUND)?,
        };
        Ok(Self { bin })
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let mut command = Command::new(&self.bin);
        command.args(args);
        let what = format!("tailscale {}", args.join(" "));
        let output = run_bounded(command, &what, TIMEOUT)?;
        if !output.status.success() {
            let message = clean(&output.stderr);
            bail!(
                "{what} failed ({}){}",
                output.status,
                if message.is_empty() {
                    String::new()
                } else {
                    format!(": {message}")
                }
            );
        }
        Ok(output.stdout)
    }

    /// The version and the backend state ("Running", "NeedsLogin", ...),
    /// logged in or not.
    pub fn state(&self) -> Result<(String, String)> {
        let text = self.run(&["status", "--json"])?;
        let status: Value = serde_json::from_str(&text).context("tailscale status: bad JSON")?;
        Ok((
            clean(status["Version"].as_str().unwrap_or_default()),
            clean(status["BackendState"].as_str().unwrap_or("unknown")),
        ))
    }

    /// The binary perch runs.
    pub fn bin(&self) -> &Path {
        &self.bin
    }

    /// The version and this machine's MagicDNS name, once logged in.
    pub fn status(&self) -> Result<(String, String)> {
        let text = self.run(&["status", "--json"])?;
        let status: Value = serde_json::from_str(&text).context("tailscale status: bad JSON")?;
        let version = clean(status["Version"].as_str().unwrap_or_default());
        let state = status["BackendState"].as_str().unwrap_or("unknown");
        if state != "Running" {
            bail!(
                "Tailscale is not connected (state {}): run `tailscale up` and log in first",
                clean(state)
            );
        }
        let name = status["Self"]["DNSName"]
            .as_str()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let valid = !name.is_empty()
            && name.len() <= 253
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.');
        if !valid {
            bail!("Tailscale has no MagicDNS name for this machine: turn on MagicDNS and HTTPS");
        }
        Ok((version, name))
    }

    /// What `tailscale serve` does on HTTPS `port` now.
    pub fn port(&self, port: u16) -> Result<Port> {
        let text = self.run(&["serve", "status", "--json"])?;
        if text.trim().is_empty() {
            return Ok(Port::Free);
        }
        let config: Value =
            serde_json::from_str(&text).context("tailscale serve status: bad JSON")?;
        Ok(port_use(&config, port))
    }

    pub fn serve(&self, port: u16, target: &str) -> Result<()> {
        self.run(&["serve", "--bg", &format!("--https={port}"), target])
            .map(drop)
    }

    pub fn serve_off(&self, port: u16) -> Result<()> {
        self.run(&["serve", &format!("--https={port}"), "off"])
            .map(drop)
    }
}

/// What a bounded run printed.
pub(super) struct Output {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

/// Run `command` without input, with a time limit and bounded output. `what`
/// names it in errors.
pub(super) fn run_bounded(mut command: Command, what: &str, timeout: Duration) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {what}"))?;
    let stdout = child.stdout.take().context("no stdout")?;
    let stderr = child.stderr.take().context("no stderr")?;
    // Readers on their own threads: a process left holding the pipes can't
    // block the reply past the deadline.
    let read = |mut pipe: Box<dyn Read + Send>| {
        let (done, output) = mpsc::channel();
        thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = (&mut pipe).take(MAX_OUTPUT).read_to_end(&mut buffer);
            let _ = done.send(buffer);
        });
        output
    };
    let (out, err) = (read(Box::new(stdout)), read(Box::new(stderr)));
    let deadline = Instant::now() + timeout;
    // This thread owns the child and reaps it, so a kill can never reach a
    // reused pid.
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{what} did not answer within {timeout:?}");
        }
        thread::sleep(Duration::from_millis(10));
    };
    let left = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(100));
    let text = |pipe: mpsc::Receiver<Vec<u8>>| {
        String::from_utf8_lossy(&pipe.recv_timeout(left).unwrap_or_default()).into_owned()
    };
    Ok(Output {
        status,
        stdout: text(out),
        stderr: text(err),
    })
}

/// Read one port out of a `tailscale serve status --json` config.
fn port_use(config: &Value, port: u16) -> Port {
    let suffix = format!(":{port}");
    let key = port.to_string();
    let funnel = config["AllowFunnel"].as_object().is_some_and(|funnel| {
        funnel
            .iter()
            .any(|(host, on)| host.ends_with(&suffix) && on.as_bool() == Some(true))
    });
    let tcp = &config["TCP"][&key];
    let web: Vec<&Value> = config["Web"]
        .as_object()
        .map(|web| {
            web.iter()
                .filter(|(host, _)| host.ends_with(&suffix))
                .map(|(_, handlers)| handlers)
                .collect()
        })
        .unwrap_or_default();
    if tcp.is_null() && web.is_empty() && !funnel {
        return Port::Free;
    }
    if funnel || tcp["HTTPS"].as_bool() != Some(true) || web.len() != 1 {
        return Port::Taken;
    }
    let handlers = web[0]["Handlers"].as_object();
    match handlers.map(|h| (h.len(), h.get("/"))) {
        Some((1, Some(root))) => match root["Proxy"].as_str() {
            Some(target) if root.as_object().is_some_and(|r| r.len() == 1) => {
                Port::Proxies(target.to_owned())
            }
            _ => Port::Taken,
        },
        _ => Port::Taken,
    }
}

pub(super) fn executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// A line of tool output fit for a reply: printable, one line, short.
pub(super) fn clean(text: &str) -> String {
    let text: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    match text.char_indices().nth(300) {
        Some((at, _)) => format!("{}...", &text[..at]),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_one_serve_port() {
        assert_eq!(port_use(&json!({}), 443), Port::Free);
        let ours = json!({
            "TCP": {"443": {"HTTPS": true}},
            "Web": {"box.example.ts.net:443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:7878"}}}}
        });
        assert_eq!(
            port_use(&ours, 443),
            Port::Proxies("http://127.0.0.1:7878".into())
        );
        assert_eq!(port_use(&ours, 8443), Port::Free);
        let mut funnel = ours.clone();
        funnel["AllowFunnel"] = json!({"box.example.ts.net:443": true});
        assert_eq!(port_use(&funnel, 443), Port::Taken);
        let two = json!({
            "TCP": {"443": {"HTTPS": true}},
            "Web": {"box.example.ts.net:443": {"Handlers": {
                "/": {"Proxy": "http://127.0.0.1:7878"}, "/x": {"Path": "/srv"}}}}
        });
        assert_eq!(port_use(&two, 443), Port::Taken);
        let forward = json!({"TCP": {"443": {"TCPForward": "127.0.0.1:22"}}});
        assert_eq!(port_use(&forward, 443), Port::Taken);
    }

    #[test]
    fn a_missing_binary_says_how_to_get_one() {
        let error = Tailscale::find(Some(Path::new("/nonexistent/tailscale")))
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("not an executable file"), "{error}");
    }
}

//! `perch upload` and `perch download`: move a file into or out of an agent
//! pane's folder (#28), over the local socket or, with `-e` / `--url`, over a
//! paired device's link. The daemon applies every rule; see `server::files`.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::Value;

use crate::server::{percent_encode, visible};
use crate::transport::{RemoteUrl, Stream};
use crate::{ipc, pairing};

const USAGE_UPLOAD: &str =
    "usage: perch upload PANE FILE [--name NAME] [--into-folder] [--rename | --replace]";
const USAGE_DOWNLOAD: &str = "usage: perch download PANE PATH [-o DEST] [--force]";
/// A link that moves nothing for this long is dropped.
const STALL: Duration = Duration::from_secs(60);
const MAX_RESPONSE_HEAD: usize = 16 * 1024;
const MAX_ERROR_BODY: u64 = 64 * 1024;

/// The daemon to talk to: the local one, or a paired remote (name, URL).
pub type Remote = Option<(String, String)>;

struct Daemon {
    stream: Stream,
    host: String,
    token: Option<String>,
}

impl Daemon {
    fn connect(remote: &Remote) -> Result<Self> {
        let daemon = match remote {
            Some((name, url)) => {
                let url = RemoteUrl::parse(url)?;
                let token = pairing::load_token(&url.token_key()).with_context(|| {
                    format!("{name} is not paired: run perch pair --redeem CODE -e {name}")
                })?;
                Self {
                    stream: url
                        .connect()
                        .with_context(|| format!("cannot reach {name}"))?,
                    host: url.authority(),
                    token: Some(token),
                }
            }
            None => {
                let socket = ipc::socket_path(&ipc::selected_env()?);
                let stream = UnixStream::connect(&socket)
                    .with_context(|| format!("no perch daemon at {}", socket.display()))?;
                Self {
                    stream: stream.into(),
                    host: "localhost".into(),
                    token: None,
                }
            }
        };
        daemon.stream.set_read_timeout(Some(STALL))?;
        daemon.stream.set_write_timeout(Some(STALL))?;
        Ok(daemon)
    }

    fn send_head(&mut self, method: &str, target: &str, length: Option<u64>) -> Result<()> {
        let mut head = format!("{method} {target} HTTP/1.1\r\nHost: {}\r\n", self.host);
        if let Some(token) = &self.token {
            head.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        if let Some(length) = length {
            head.push_str(&format!(
                "Content-Type: application/octet-stream\r\nContent-Length: {length}\r\n"
            ));
        }
        head.push_str("\r\n");
        self.stream.write_all(head.as_bytes())?;
        self.stream.flush()?;
        Ok(())
    }

    /// The status, the declared length and the body as a reader.
    fn response(mut self) -> Result<(u16, u64, impl Read)> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let end = loop {
            if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            ensure!(buf.len() <= MAX_RESPONSE_HEAD, "oversized answer");
            let n = self.stream.read(&mut chunk).context("reading the answer")?;
            ensure!(n > 0, "the daemon closed the connection without an answer");
            buf.extend_from_slice(&chunk[..n]);
        };
        let rest = buf.split_off(end);
        let head = String::from_utf8_lossy(&buf).into_owned();
        let status = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .context("not an HTTP answer")?;
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, value)| value.trim().parse().ok())
            .context("the answer has no length")?;
        let body = io::Cursor::new(rest).chain(self.stream).take(length);
        Ok((status, length, body))
    }
}

fn failure(status: u16, body: impl Read) -> anyhow::Error {
    let mut text = Vec::new();
    // Whatever arrived is enough to explain the status.
    let _ = body.take(MAX_ERROR_BODY).read_to_end(&mut text);
    let why = serde_json::from_slice::<Value>(&text)
        .ok()
        .and_then(|v| v.get("error")?.as_str().map(str::to_owned));
    match why {
        Some(why) => anyhow!("{}", visible(&why)),
        None => anyhow!("the daemon answered {status} (is it a perch with file transfer?)"),
    }
}

pub fn run(cmd: &str, args: &[String], remote: Remote) -> Result<()> {
    match cmd {
        "upload" => upload(args, &remote),
        _ => download(args, &remote),
    }
}

fn pane_id(arg: Option<&&String>, usage: &str) -> Result<u32> {
    arg.and_then(|s| s.parse().ok())
        .with_context(|| usage.to_owned())
}

fn upload(args: &[String], remote: &Remote) -> Result<()> {
    let (mut name, mut dest, mut exists, mut plain) = (None, "uploads", "fail", Vec::new());
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--name" => name = Some(it.next().context(USAGE_UPLOAD)?.clone()),
            "--into-folder" => dest = "folder",
            "--rename" if exists == "fail" => exists = "rename",
            "--replace" if exists == "fail" => exists = "replace",
            flag if flag.starts_with('-') => bail!(USAGE_UPLOAD),
            _ => plain.push(arg),
        }
    }
    ensure!(plain.len() == 2, USAGE_UPLOAD);
    let pane = pane_id(plain.first(), USAGE_UPLOAD)?;
    let source = Path::new(plain[1]);
    // Checked before opening: opening a FIFO would block.
    let meta = fs::metadata(source).with_context(|| format!("reading {}", source.display()))?;
    ensure!(meta.is_file(), "{} is not a plain file", source.display());
    let file = File::open(source).with_context(|| format!("opening {}", source.display()))?;
    let length = meta.len();
    let name = match name {
        Some(name) => name,
        None => source
            .file_name()
            .context(USAGE_UPLOAD)?
            .to_string_lossy()
            .into_owned(),
    };
    let target = format!(
        "/files/{pane}?name={}&dest={dest}&exists={exists}",
        percent_encode(&name)
    );
    let mut daemon = Daemon::connect(remote)?;
    daemon.send_head("PUT", &target, Some(length))?;
    // A refusal closes our side early: its answer says more than the error.
    let sent = io::copy(&mut file.take(length), &mut daemon.stream)
        .and_then(|sent| daemon.stream.flush().map(|()| sent));
    if let Ok(sent) = &sent {
        ensure!(
            *sent == length,
            "{} shrank while it was sent",
            source.display()
        );
    }
    let (status, _, body) = match (daemon.response(), sent) {
        (Ok(response), _) => response,
        (Err(_), Err(error)) => return Err(error).context("sending the file"),
        (Err(error), Ok(_)) => return Err(error),
    };
    if status != 200 {
        return Err(failure(status, body));
    }
    let reply: Value = serde_json::from_reader(body).context("reading the answer")?;
    let path = reply["path"].as_str().context("the answer has no path")?;
    println!("{}", visible(path));
    Ok(())
}

fn download(args: &[String], remote: &Remote) -> Result<()> {
    let (mut out, mut force, mut plain) = (None, false, Vec::new());
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-o" | "--output" => out = Some(PathBuf::from(it.next().context(USAGE_DOWNLOAD)?)),
            "--force" => force = true,
            flag if flag.starts_with('-') => bail!(USAGE_DOWNLOAD),
            _ => plain.push(arg),
        }
    }
    ensure!(plain.len() == 2, USAGE_DOWNLOAD);
    let pane = pane_id(plain.first(), USAGE_DOWNLOAD)?;
    let path = plain[1].as_str();
    let name = path.rsplit('/').next().unwrap_or_default();
    ensure!(!matches!(name, "" | "." | ".."), USAGE_DOWNLOAD);
    let dest = match out {
        Some(dir) if dir.is_dir() => dir.join(name),
        Some(file) => file,
        None => PathBuf::from(name),
    };
    ensure!(
        force || fs::symlink_metadata(&dest).is_err(),
        "{} exists already; pass --force to replace it",
        dest.display()
    );
    let mut daemon = Daemon::connect(remote)?;
    daemon.send_head(
        "GET",
        &format!("/files/{pane}?path={}", percent_encode(path)),
        None,
    )?;
    let (status, length, mut body) = daemon.response()?;
    if status != 200 {
        return Err(failure(status, body));
    }
    let folder = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // Removed again unless the whole file arrives.
    let mut partial = tempfile::Builder::new()
        .prefix(".perch-part-")
        .tempfile_in(folder)
        .with_context(|| format!("creating a file in {}", folder.display()))?;
    let got = io::copy(&mut body, &mut partial).context("receiving the file")?;
    ensure!(got == length, "the download ended early");
    if force {
        partial.persist(&dest)
    } else {
        partial.persist_noclobber(&dest)
    }
    .with_context(|| format!("writing {}", dest.display()))?;
    println!("{}", dest.display());
    Ok(())
}

//! Dictation (#63): `PUT /dictate?model=small&language=auto` turns a short
//! recording into text with a speech engine on the daemon's host (whisper.cpp
//! by default), `GET /dictate` says whether that works here.
//!
//! Only a paired device with full scope may ask, over the TCP listener. The
//! audio must be the one format the web client writes (16 kHz mono 16-bit WAV
//! with a plain 44-byte header), no longer than `[dictation] max_seconds`. The
//! engine and its arguments come from the config file alone: a client picks a
//! model size and a language from fixed lists, nothing else. The recording
//! lies in a private folder under the daemon's runtime directory while the
//! engine reads it and is removed with it; the text goes back to the client
//! and is neither stored nor logged.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::DictationConfig;
use crate::transport::Stream;

use super::agent::invisible;
use super::files::{self, Files, Link, Peer, Refusal};

pub(super) mod setup;

const PATH: &str = "/dictate";
/// The model sizes a client may name.
pub const MODELS: [&str; 5] = ["tiny", "base", "small", "medium", "large-v3"];
pub const LANGUAGES: [&str; 3] = ["auto", "de", "en"];
const DEFAULT_ENGINE: &str = "whisper-cli";
/// The header of a canonical PCM WAV file.
const WAV_HEADER: usize = 44;
const BYTES_PER_SECOND: u64 = 16_000 * 2;
/// The longest recording any configuration allows.
const MAX_SECONDS: u64 = 600;
/// Recordings taken at once, in total and per device.
pub const MAX_RUNNING: usize = 2;
const MAX_DEVICE_RUNNING: usize = 1;
/// Engine output kept; more means it is not a transcript.
const MAX_TEXT: u64 = 64 * 1024;
/// The least and most time one transcription gets; in between, four times the
/// length of the recording.
const MIN_RUN: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 60 });
const MAX_RUN: Duration = Duration::from_secs(900);
/// How long the engine's output may stay open after it exited.
const TAIL: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 100 });

/// What the daemon needs to take recordings. Off until [`Dictation::open`].
#[derive(Default)]
pub struct Dictation {
    engine: Option<Engine>,
    running: Mutex<Vec<String>>,
}

struct Engine {
    cfg: DictationConfig,
    /// Where recordings lie while the engine reads them.
    scratch: PathBuf,
    /// The whisper.cpp build perch installs itself (#72), if it has one.
    own: Option<PathBuf>,
}

/// One running transcription, released on drop.
struct Slot<'a> {
    dictation: &'a Dictation,
    device: String,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut running = self.dictation.running();
        if let Some(at) = running.iter().position(|d| *d == self.device) {
            running.swap_remove(at);
        }
    }
}

impl Dictation {
    /// Take recordings, keeping them under `scratch`, which is emptied first:
    /// a daemon that was killed may have left one behind.
    pub fn open(cfg: &DictationConfig, scratch: PathBuf, config_file: &Path) -> Self {
        if fs::symlink_metadata(&scratch).is_ok_and(|meta| meta.is_dir()) {
            let _ = fs::remove_dir_all(&scratch);
        }
        Self {
            engine: Some(Engine {
                cfg: cfg.clone(),
                scratch,
                own: setup::own_engine(config_file),
            }),
            ..Self::default()
        }
    }

    fn running(&self) -> MutexGuard<'_, Vec<String>> {
        self.running
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn reserve(&self, device: &str) -> Option<Slot<'_>> {
        let mut running = self.running();
        if running.len() >= MAX_RUNNING
            || running.iter().filter(|d| *d == device).count() >= MAX_DEVICE_RUNNING
        {
            return None;
        }
        running.push(device.to_owned());
        Some(Slot {
            dictation: self,
            device: device.to_owned(),
        })
    }
}

impl Engine {
    fn max_seconds(&self) -> u64 {
        self.cfg.max_seconds.clamp(1, MAX_SECONDS)
    }

    fn max_bytes(&self) -> u64 {
        WAV_HEADER as u64 + self.max_seconds() * BYTES_PER_SECOND
    }

    fn template(&self) -> Vec<String> {
        if !self.cfg.command.is_empty() {
            return self.cfg.command.clone();
        }
        [
            DEFAULT_ENGINE,
            "-m",
            "{model}",
            "-f",
            "{audio}",
            "-l",
            "{language}",
            "-nt",
            "-np",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    /// The engine's program: an absolute path, or a name found in an absolute
    /// `PATH` entry (never relative to where the engine runs).
    fn program(&self) -> Result<PathBuf, String> {
        let template = self.template();
        let name = template.first().map(String::as_str).unwrap_or_default();
        let path = Path::new(name);
        if path.is_absolute() {
            return executable(path).then(|| path.to_owned()).ok_or_else(|| {
                format!("the [dictation] command {name} is not an executable file")
            });
        }
        if name.is_empty() || name.contains('/') {
            return Err("the [dictation] command needs an absolute path or a program name".into());
        }
        on_path(std::env::var_os("PATH"), name)
            .or_else(|| self.own_program())
            .ok_or_else(|| {
                format!(
                    "{name} is not on the server's PATH: install whisper.cpp there, or set \
                     [dictation] command in config.toml"
                )
            })
    }

    /// perch's own install, used when nothing else names an engine.
    fn own_program(&self) -> Option<PathBuf> {
        self.own
            .clone()
            .filter(|path| self.cfg.command.is_empty() && setup::installed(path))
    }

    fn models_dir(&self) -> Option<PathBuf> {
        self.cfg
            .models_dir
            .clone()
            .or_else(|| dirs::data_dir().map(|dir| dir.join("perch").join("whisper")))
            .filter(|dir| dir.is_absolute())
    }

    fn needs_model_file(&self) -> bool {
        self.template().iter().any(|arg| arg.contains("{model}"))
    }

    fn model_file(&self, size: &str) -> Option<PathBuf> {
        self.models_dir()
            .map(|dir| dir.join(format!("ggml-{size}.bin")))
            .filter(|file| file.is_file())
    }

    fn installed(&self, size: &str) -> bool {
        !self.needs_model_file() || self.model_file(size).is_some()
    }

    fn status(&self) -> Value {
        let models: Vec<Value> = MODELS
            .iter()
            .map(|size| json!({"id": size, "installed": self.installed(size)}))
            .collect();
        let (available, reason) = if !self.cfg.enabled {
            (false, Some("dictation is turned off in config.toml".into()))
        } else if let Err(reason) = self.program() {
            (false, Some(reason))
        } else if !MODELS.iter().any(|size| self.installed(size)) {
            let dir = self.models_dir().unwrap_or_default();
            (
                false,
                Some(format!(
                    "no Whisper model on the server: put ggml-<size>.bin into {}",
                    dir.display()
                )),
            )
        } else {
            (true, None)
        };
        json!({
            "ok": true,
            "available": available,
            "reason": reason,
            "engine": self.name(),
            "models": models,
            "max_seconds": self.max_seconds(),
            "installable": self.installable(),
        })
    }

    /// What the client calls the engine.
    fn name(&self) -> String {
        if self.cfg.command.is_empty() {
            return "Whisper".into();
        }
        Path::new(&self.cfg.command[0])
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "custom engine".into())
    }

    fn argv(&self, audio: &Path, size: &str, language: &str) -> Result<Vec<OsString>, Refusal> {
        let model = if self.needs_model_file() {
            self.model_file(size).ok_or_else(|| {
                Refusal::new(409, format!("the {size} model is not on the server"))
            })?
        } else {
            PathBuf::new()
        };
        Ok(self
            .template()
            .iter()
            .skip(1)
            .map(|arg| substitute(arg, audio, &model, size, language))
            .collect())
    }
}

/// Replace the placeholders in one argument, once, left to right: a value that
/// looks like a placeholder stays as it is.
fn substitute(arg: &str, audio: &Path, model: &Path, size: &str, language: &str) -> OsString {
    let values: [(&str, &std::ffi::OsStr); 4] = [
        ("{audio}", audio.as_os_str()),
        ("{model}", model.as_os_str()),
        ("{size}", size.as_ref()),
        ("{language}", language.as_ref()),
    ];
    let mut out = OsString::new();
    let mut rest = arg;
    while let Some((at, (key, value))) = values
        .iter()
        .filter_map(|pair| rest.find(pair.0).map(|at| (at, pair)))
        .min_by_key(|(at, _)| *at)
    {
        out.push(&rest[..at]);
        out.push(value);
        rest = &rest[at + key.len()..];
    }
    out.push(rest);
    out
}

/// `name` in an absolute entry of `path`.
fn on_path(path: Option<OsString>, name: &str) -> Option<PathBuf> {
    path.iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(name))
        .find(|path| path.is_absolute() && executable(path))
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Whether a request head is for this endpoint.
pub fn handles(head: &[u8]) -> bool {
    head.split(|byte| *byte == b' ')
        .nth(1)
        .is_some_and(|target| {
            target
                .strip_prefix(PATH.as_bytes())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"?"))
        })
}

#[derive(Debug)]
enum Op {
    Status,
    Transcribe {
        size: &'static str,
        language: &'static str,
        length: u64,
    },
}

/// An authorized request.
#[derive(Debug)]
pub struct Request {
    op: Op,
    pub device: String,
    expect_continue: bool,
}

/// Check who asks and what for. Nothing of the body is read here.
pub fn parse(files: &Files, head: &[u8], peer: Peer) -> Result<Request, Refusal> {
    let bad = |why: &str| Refusal::new(400, why);
    let head = files::request_head(head)?;
    // A recording is a write: the cookie alone needs the app's own origin.
    let writes = head.method == "PUT";
    let Some(device) = files::authorize(&head, writes, peer)? else {
        return Err(Refusal::new(403, "dictation is for paired devices"));
    };
    let (path, query) = head.target.split_once('?').unwrap_or((head.target, ""));
    if path != PATH {
        return Err(Refusal::new(404, "not found"));
    }
    let Some(engine) = &files.dictation.engine else {
        return Err(Refusal::new(404, "not found"));
    };
    let length = head.content_length()?;
    let drain = length.unwrap_or(0).min(engine.max_bytes() * 2);
    let authenticated = |mut refusal: Refusal| {
        refusal.drain = drain;
        refusal
    };
    let mut params = files::parse_query(query).ok_or_else(|| authenticated(bad("bad query")))?;
    let op = match head.method {
        "GET" => Op::Status,
        "PUT" => {
            let mut pick = |name: &str, default: &str, allowed: &[&'static str]| {
                let value = params.remove(name).unwrap_or_else(|| default.to_owned());
                allowed
                    .iter()
                    .find(|a| **a == value)
                    .copied()
                    .ok_or_else(|| authenticated(bad(&format!("unknown {name}"))))
            };
            let size = pick("model", "small", &MODELS)?;
            let language = pick("language", "auto", &LANGUAGES)?;
            if !engine.cfg.enabled {
                return Err(authenticated(Refusal::new(
                    403,
                    "dictation is turned off in config.toml",
                )));
            }
            if head.only("transfer-encoding")?.is_some() {
                return Err(authenticated(bad(
                    "send the recording with a Content-Length, not chunked",
                )));
            }
            let length = length
                .ok_or_else(|| authenticated(Refusal::new(411, "Content-Length is missing")))?;
            if length > engine.max_bytes() {
                return Err(authenticated(Refusal::new(
                    413,
                    format!(
                        "the recording is longer than {} seconds",
                        engine.max_seconds()
                    ),
                )));
            }
            if length <= WAV_HEADER as u64 {
                return Err(authenticated(bad("the recording is empty")));
            }
            Op::Transcribe {
                size,
                language,
                length,
            }
        }
        _ => return Err(authenticated(Refusal::new(405, "method not allowed"))),
    };
    if !params.is_empty() {
        return Err(authenticated(bad("unknown query parameter")));
    }
    let expect_continue = head
        .only("expect")?
        .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"));
    Ok(Request {
        op,
        device,
        expect_continue,
    })
}

/// Whether the header is the canonical one for `length` bytes of 16 kHz mono
/// 16-bit PCM. Anything else never reaches the engine.
fn valid_wav(header: &[u8; WAV_HEADER], length: u64) -> bool {
    let Some(data) = length.checked_sub(WAV_HEADER as u64) else {
        return false;
    };
    let (Ok(data32), Ok(riff32)) = (u32::try_from(data), u32::try_from(length - 8)) else {
        return false;
    };
    let mut expected = [0u8; WAV_HEADER];
    expected[0..4].copy_from_slice(b"RIFF");
    expected[4..8].copy_from_slice(&riff32.to_le_bytes());
    expected[8..16].copy_from_slice(b"WAVEfmt ");
    expected[16..20].copy_from_slice(&16u32.to_le_bytes());
    expected[20..22].copy_from_slice(&1u16.to_le_bytes());
    expected[22..24].copy_from_slice(&1u16.to_le_bytes());
    expected[24..28].copy_from_slice(&16_000u32.to_le_bytes());
    expected[28..32].copy_from_slice(&32_000u32.to_le_bytes());
    expected[32..34].copy_from_slice(&2u16.to_le_bytes());
    expected[34..36].copy_from_slice(&16u16.to_le_bytes());
    expected[36..40].copy_from_slice(b"data");
    expected[40..44].copy_from_slice(&data32.to_le_bytes());
    data > 0 && data % 2 == 0 && *header == expected
}

/// The transcript as one block of plain text: engine markers such as
/// `[BLANK_AUDIO]` and control characters are dropped.
fn clean(raw: &str) -> String {
    let lines: Vec<String> = raw
        .lines()
        .map(|line| {
            let line: String = line
                .chars()
                .map(|c| if c.is_whitespace() { ' ' } else { c })
                .filter(|&c| !c.is_control() && !invisible(c))
                .collect();
            line.trim().to_owned()
        })
        .filter(|line| !line.is_empty() && line != "[BLANK_AUDIO]")
        .collect();
    lines.join(" ")
}

/// A transcription that has its slot and an engine to run.
pub struct Admitted<'a> {
    program: PathBuf,
    _slot: Slot<'a>,
}

/// Take a slot for a recording (a status question needs none). Asked while the
/// connection still counts against the pre-auth budget, so refused senders and
/// the draining of their bodies stay bounded.
pub fn admit<'a>(files: &'a Files, request: &Request) -> Result<Option<Admitted<'a>>, Refusal> {
    let Op::Transcribe { length, .. } = request.op else {
        return Ok(None);
    };
    let refused = |status: u16, message: String| {
        let mut refusal = Refusal::new(status, message);
        refusal.drain = length;
        refusal
    };
    let dictation = &files.dictation;
    let Some(engine) = &dictation.engine else {
        return Err(refused(404, "not found".into()));
    };
    let Some(slot) = dictation.reserve(&request.device) else {
        return Err(refused(
            503,
            "another recording is being transcribed, try again".into(),
        ));
    };
    let program = engine.program().map_err(|reason| refused(409, reason))?;
    Ok(Some(Admitted {
        program,
        _slot: slot,
    }))
}

/// Carry out an authorized request. `rest` is what of the body arrived with
/// the head; `alive` says whether the device is still paired.
pub fn run(
    files: &Arc<Files>,
    conn: Stream,
    request: Request,
    admitted: Option<Admitted>,
    rest: &[u8],
    alive: &dyn Fn() -> bool,
) -> io::Result<()> {
    let dictation = &files.dictation;
    let Some(engine) = &dictation.engine else {
        return files::refuse(conn, rest.len(), Refusal::new(404, "not found"));
    };
    let Request {
        op,
        device,
        expect_continue,
    } = request;
    let Op::Transcribe {
        size,
        language,
        length,
    } = op
    else {
        return answer(conn, 200, &engine.status());
    };
    // Holds the slot until the answer is out.
    let Some(admitted) = admitted else {
        return files::refuse(conn, rest.len(), Refusal::new(500, "not admitted"));
    };
    let refuse = |conn: Stream, mut refusal: Refusal| {
        refusal.drain = length;
        files::refuse(conn, rest.len(), refusal)
    };
    // Dropped on every way out of here, and the recording with it.
    let scratch = match scratch(&engine.scratch) {
        Ok(scratch) => scratch,
        Err(error) => {
            eprintln!("perch: dictation: no scratch folder: {error}");
            return refuse(conn, Refusal::new(500, "could not keep the recording"));
        }
    };
    let audio = scratch.path().join("audio.wav");
    let argv = match engine.argv(&audio, size, language) {
        Ok(argv) => argv,
        Err(refusal) => return refuse(conn, refusal),
    };
    let mut link = Link::new(conn, files, alive)?;
    if expect_continue {
        link.send(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let seconds = (length - WAV_HEADER as u64).div_ceil(BYTES_PER_SECOND);
    let outcome = match record(&mut link, &audio, rest, length) {
        Err(error) => Err(Refusal::new(400, format!("upload failed: {error}"))),
        Ok(()) => {
            let limit = (Duration::from_secs(seconds * 4)).clamp(MIN_RUN, MAX_RUN);
            // The engine's limit ends it, not the one for the upload.
            link.allow(limit + TAIL * 2);
            transcribe(&mut link, &admitted.program, &argv, scratch.path(), limit)
        }
    };
    // Gone before the client hears back.
    let gone = scratch.close();
    if let Err(error) = gone {
        eprintln!("perch: dictation: removing a recording: {error}");
    }
    let (status, body) = match outcome {
        Ok(text) if alive() => {
            eprintln!("perch: {device} dictated {seconds} s of audio");
            (200, json!({"ok": true, "text": text}))
        }
        Ok(_) => (401, json!({"ok": false, "error": "the device was revoked"})),
        Err(refusal) => (
            refusal.status,
            json!({"ok": false, "error": refusal.message}),
        ),
    };
    answer(link.into_conn(), status, &body)
}

fn answer(mut conn: Stream, status: u16, body: &Value) -> io::Result<()> {
    conn.set_write_timeout(Some(TAIL))?;
    conn.write_all(&files::json_response(status, body))?;
    conn.flush()?;
    conn.shutdown(Shutdown::Write)
}

/// A private folder for one recording.
fn scratch(root: &Path) -> anyhow::Result<tempfile::TempDir> {
    crate::ipc::ensure_private_dir(root)?;
    Ok(tempfile::Builder::new().prefix("rec-").tempdir_in(root)?)
}

/// Check the header, then store the whole recording.
fn record(link: &mut Link, audio: &Path, rest: &[u8], length: u64) -> io::Result<()> {
    let first = rest
        .len()
        .min(usize::try_from(length).unwrap_or(usize::MAX));
    let mut head = rest[..first].to_vec();
    let mut buf = vec![0u8; 64 * 1024];
    while head.len() < WAV_HEADER {
        let want = WAV_HEADER - head.len();
        let n = link.receive(&mut buf[..want])?;
        head.extend_from_slice(&buf[..n]);
    }
    let header: [u8; WAV_HEADER] = head[..WAV_HEADER].try_into().expect("just filled");
    if !valid_wav(&header, length) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a 16 kHz mono 16-bit WAV recording",
        ));
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(audio)?;
    file.write_all(&head)?;
    let mut left = length - head.len() as u64;
    while left > 0 {
        let want = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = link.receive(&mut buf[..want])?;
        file.write_all(&buf[..n])?;
        left -= n as u64;
    }
    Ok(())
}

/// Run the engine on the recording and return what it printed. It is killed
/// with its process group when it takes too long, the client goes away, the
/// device is revoked or the daemon stops.
fn transcribe(
    link: &mut Link,
    program: &Path,
    argv: &[OsString],
    dir: &Path,
    limit: Duration,
) -> Result<String, Refusal> {
    let failed = |why: &str| Refusal::new(502, why.to_owned());
    let mut command = Command::new(program);
    command
        .args(argv)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for name in ["PARENT", "SOCKET", "PANE_TOKEN"] {
        for var in crate::compat::env_names(name) {
            command.env_remove(var);
        }
    }
    // A session of its own, so that whatever it starts dies with it.
    // SAFETY: setsid and prctl are async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            // Also ends with a daemon that is killed or crashes. The signal
            // follows the spawning thread, which stays here until the engine
            // is gone.
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = super::reaper::own(|| command.spawn(), |c| Some(c.id())).map_err(|error| {
        eprintln!("perch: dictation: starting {}: {error}", program.display());
        failed("the speech engine did not start")
    })?;
    let Some(stdout) = child.stdout.take() else {
        stop(&mut child);
        return Err(failed("the speech engine has no output"));
    };
    let (done, output) = mpsc::channel();
    thread::spawn(move || {
        let mut text = Vec::new();
        let mut pipe = stdout.take(MAX_TEXT + 1);
        let read = pipe.read_to_end(&mut text).map(|_| text);
        // Keep draining, so an engine that says too much still ends.
        let _ = io::copy(&mut pipe.into_inner(), &mut io::sink());
        let _ = done.send(read);
    });
    let deadline = Instant::now() + limit;
    loop {
        match exited(child.id()) {
            Ok(true) => break,
            Ok(false) => {}
            Err(_) => {
                stop(&mut child);
                return Err(failed("the speech engine was lost"));
            }
        }
        if Instant::now() >= deadline {
            stop(&mut child);
            return Err(Refusal::new(504, "transcription took too long"));
        }
        if let Err(error) = link.waiting() {
            stop(&mut child);
            return Err(Refusal::new(400, format!("transcription stopped: {error}")));
        }
        thread::sleep(POLL);
    }
    // Whatever is left of its group dies while the engine, unreaped, still
    // holds the group's number: no stranger can have taken it.
    let leftover = output.recv_timeout(TAIL);
    kill_group(child.id());
    let status = child
        .wait()
        .map_err(|_| failed("the speech engine was lost"))?;
    let text = match leftover {
        Ok(Ok(text)) => text,
        Ok(Err(_)) | Err(RecvTimeoutError::Disconnected) => {
            return Err(failed("the speech engine's output was lost"));
        }
        // Something the engine started still held the pipe.
        Err(RecvTimeoutError::Timeout) => {
            return Err(failed("the speech engine left a process behind"));
        }
    };
    if !status.success() {
        eprintln!("perch: dictation: the speech engine failed ({status})");
        return Err(failed("the speech engine failed"));
    }
    if text.len() as u64 > MAX_TEXT {
        return Err(failed("the speech engine printed too much"));
    }
    Ok(clean(&String::from_utf8_lossy(&text)))
}

/// Whether the engine has exited, without reaping it.
fn exited(pid: u32) -> io::Result<bool> {
    // SAFETY: waitid fills `info`; WNOWAIT leaves the child waitable.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc == -1 {
        let error = io::Error::last_os_error();
        return match error.kind() {
            io::ErrorKind::Interrupted => Ok(false),
            _ => Err(error),
        };
    }
    // SAFETY: si_pid is set (or left zero) for WEXITED.
    Ok(unsafe { info.si_pid() } != 0)
}

fn kill_group(pid: u32) {
    if let Ok(pid) = libc::pid_t::try_from(pid)
        && pid > 1
    {
        // SAFETY: signals the process group the engine leads, if any is left.
        unsafe { libc::killpg(pid, libc::SIGKILL) };
    }
}

fn stop(child: &mut Child) {
    kill_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests;

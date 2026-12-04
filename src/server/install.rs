//! Suggest and install providers (#79).
//!
//! Setup looks for local model runtimes (Ollama, LM Studio) and agent CLIs
//! and suggests what fits. Installing takes a package from a vetted list:
//! one exact version per platform with its SHA-256. The client is shown the
//! whole plan first (URL, hash, folder, the exact commands, the preset and
//! the agent config perch will write) and confirms it by sending back the
//! plan's own hash, so what runs is what was shown. The archive is checked
//! before anything is unpacked, nothing downloaded runs before that, and the
//! result lives in a perch-owned folder with the hash recorded next to it.
//! No shell, no `curl | sh`.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::config::Preset;
use crate::proto::ServerMsg;

use super::state::{IN_PANE, Server};
use super::tailscale::{clean, run_bounded};
use super::{ClientId, ServerEvent};

/// One downloadable build of a package for this machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Artifact {
    pub package: String,
    pub name: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    /// The one file taken out of the archive: the program.
    pub member: String,
    /// What the preset runs after the program, e.g. `["acp"]`.
    pub args: Vec<String>,
    /// The agent config format perch writes for a local runtime.
    pub config: String,
}

/// The vetted list: (package, name, version, arch, url, sha256).
const VETTED: &[(&str, &str, &str, &str, &str, &str)] = &[
    (
        "opencode",
        "OpenCode",
        "2.4.4",
        "x86_64",
        "https://github.com/sst/opencode/releases/download/v2.4.4/opencode-linux-x64.tar.gz",
        "c70a43cb2fbbf9724aaba2c7fa47124f5af434f382083fab01508e08ed51c93c",
    ),
    (
        "opencode",
        "OpenCode",
        "2.4.4",
        "aarch64",
        "https://github.com/sst/opencode/releases/download/v2.4.4/opencode-linux-arm64.tar.gz",
        "dabc62db332545a43a8fa176fefd99294527ddf44d882772a6a9b527430a2e9a",
    ),
];

/// The vetted packages for this machine.
pub(crate) fn vetted() -> Vec<Artifact> {
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    VETTED
        .iter()
        .filter(|v| v.3 == std::env::consts::ARCH)
        .map(|&(package, name, version, _, url, sha256)| Artifact {
            package: package.into(),
            name: name.into(),
            version: version.into(),
            url: url.into(),
            sha256: sha256.into(),
            member: "opencode".into(),
            args: vec!["acp".into()],
            config: "opencode".into(),
        })
        .collect()
}

/// What install needs besides the server: the list, where runtimes listen,
/// which URL schemes curl may fetch, and whether an install is running.
pub(crate) struct Installer {
    pub catalog: Vec<Artifact>,
    pub ollama: String,
    pub lmstudio: String,
    pub protocols: &'static str,
    pub busy: Arc<AtomicBool>,
    /// A `provider_suggest` probe is running: one at a time.
    pub probing: Arc<AtomicBool>,
}

impl Default for Installer {
    fn default() -> Self {
        // Ollama's own variable, when it is a plain host:port.
        let ollama = std::env::var("OLLAMA_HOST")
            .ok()
            .filter(|h| host_port(h))
            .unwrap_or_else(|| "127.0.0.1:11434".into());
        Installer {
            catalog: vetted(),
            ollama,
            lmstudio: "127.0.0.1:1234".into(),
            protocols: "=https",
            busy: Default::default(),
            probing: Default::default(),
        }
    }
}

fn host_port(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 255
        && text.contains(':')
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-' | b'[' | b']'))
}

/// A model name a runtime lists: a short token; `/` allowed (`hf.co/x/y`).
fn runtime_model(name: &str) -> bool {
    (1..=128).contains(&name.len())
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-' | '/'))
}

const MAX_BODY: u64 = 256 * 1024;
const PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const PROBE_DEADLINE: Duration = Duration::from_secs(3);

/// The address of `host`: an IP literal or `localhost`, never a DNS lookup.
fn runtime_addr(host: &str) -> Option<SocketAddr> {
    let host = match host.strip_prefix("localhost:") {
        Some(port) => format!("127.0.0.1:{port}"),
        None => host.to_owned(),
    };
    host.parse().ok()
}

/// `GET path` over plain HTTP on a runtime; its JSON body. Bounded in size
/// and in total time, not just per read.
fn get_json(addr: SocketAddr, host: &str, path: &str) -> Result<Value> {
    let deadline = Instant::now() + PROBE_DEADLINE;
    let mut stream = TcpStream::connect_timeout(&addr, PROBE_TIMEOUT)?;
    stream.set_read_timeout(Some(PROBE_TIMEOUT))?;
    stream.set_write_timeout(Some(PROBE_TIMEOUT))?;
    let request =
        format!("GET {path} HTTP/1.0\r\nHost: {host}\r\nAccept: application/json\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    loop {
        ensure!(Instant::now() < deadline, "the runtime took too long");
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        ensure!(
            raw.len() as u64 <= MAX_BODY,
            "the runtime's answer is too long"
        );
    }
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n").context("no HTTP answer")?;
    let status = head.lines().next().unwrap_or_default();
    ensure!(
        status.split_whitespace().nth(1) == Some("200"),
        "the runtime answered {}",
        clean(status)
    );
    Ok(serde_json::from_str(body)?)
}

/// Whether the process listening on loopback `port` is this user's or a
/// system service's (uid below 1000, like the `ollama` service user), not
/// another login on the same machine.
fn trusted_listener(port: u16) -> bool {
    super::ports::listener_uid(port).is_some_and(|uid| uid == crate::ipc::uid() || uid < 1000)
}

/// A runtime found on this machine, with the models it serves. `local` is
/// false for an `OLLAMA_HOST` elsewhere; such a runtime is listed but never
/// suggested. A loopback port held by another user is not listed at all.
fn runtime(id: &str, host: &str) -> Option<Value> {
    let (name, path, list, key) = match id {
        "ollama" => ("Ollama", "/api/tags", "models", "name"),
        _ => ("LM Studio", "/v1/models", "data", "id"),
    };
    let addr = runtime_addr(host)?;
    let local = addr.ip().is_loopback();
    if local && !trusted_listener(addr.port()) {
        return None;
    }
    let body = get_json(addr, host, path).ok()?;
    let models: Vec<&str> = body[list]
        .as_array()?
        .iter()
        .filter_map(|m| m[key].as_str())
        .filter(|m| runtime_model(m))
        .take(64)
        .collect();
    Some(json!({
        "id": id,
        "name": name,
        "base_url": format!("http://{host}/v1"),
        "models": models,
        "local": local,
    }))
}

/// What is recorded next to an installed package.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    package: String,
    version: String,
    url: String,
    sha256: String,
    /// The unpacked program's own hash, checked again before it is reused.
    program_sha256: String,
    installed_at: u64,
}

fn read_record(folder: &Path) -> Option<Record> {
    serde_json::from_slice(&fs::read(folder.join("install.json")).ok()?).ok()
}

/// What install will do, shown to the user before anything runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Plan {
    pub artifact: Artifact,
    pub folder: PathBuf,
    pub program: PathBuf,
    /// The exact commands, as argument lists.
    pub commands: Vec<Vec<String>>,
    pub preset: String,
    pub preset_command: Vec<String>,
    /// The agent config file perch writes and its content.
    pub agent_config: Option<(PathBuf, Value)>,
    /// What else the user should know: unencrypted traffic, a replaced
    /// preset, how the agent config combines with others.
    pub notes: Vec<String>,
}

impl Plan {
    /// The hash a client sends back to confirm this exact plan.
    pub fn confirm(&self) -> Result<String> {
        Ok(hex(&Sha256::digest(serde_json::to_vec(self)?)))
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// An OpenAI-compatible base URL the user typed: http(s), no credentials,
/// no spaces, short.
fn base_url_ok(url: &str) -> bool {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"));
    rest.is_some_and(|rest| {
        let host = rest.split('/').next().unwrap_or_default();
        !host.is_empty()
            && !host.contains('@')
            && url.len() <= 512
            && url.chars().all(|c| c.is_ascii_graphic())
    })
}

/// OpenCode's config: it asks before edits, commands and fetches, so
/// perch's approvals see them (OpenCode allows them by default), and with a
/// runtime, that runtime's model.
fn opencode_config(runtime: Option<(&str, &str, &str, &str)>) -> Value {
    let mut config = json!({
        "$schema": "https://opencode.ai/config.json",
        "permission": {"edit": "ask", "bash": "ask", "webfetch": "ask"},
    });
    if let Some((key, title, base_url, model)) = runtime {
        config["model"] = json!(format!("{key}/{model}"));
        config["provider"] = json!({
            key: {
                "npm": "@ai-sdk/openai-compatible",
                "name": title,
                "options": {"baseURL": base_url},
                "models": {model: {"name": model}},
            }
        });
    }
    config
}

/// Create `dir` (mode 0700) if it is missing and check it: a real folder,
/// not a link, ours, and writable by nobody else.
fn private_dir(dir: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
    }
    let meta = fs::symlink_metadata(dir)?;
    ensure!(
        meta.is_dir() && meta.uid() == crate::ipc::uid() && meta.permissions().mode() & 0o022 == 0,
        "{} is not a private folder of this user: remove it first",
        dir.display()
    );
    Ok(())
}

fn sha256_file(file: &mut File) -> Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    std::io::copy(file, &mut hasher)?;
    Ok(hex(&hasher.finalize()))
}

/// Download, check and unpack `plan`; nothing it fetched runs here. Returns
/// the recorded hash.
pub(crate) fn fetch(plan: &Plan, protocols: &str) -> Result<String> {
    let a = &plan.artifact;
    let package = plan.folder.parent().context("no package folder")?;
    let providers = package.parent().context("no providers folder")?;
    for dir in [providers, package, &plan.folder] {
        private_dir(dir)?;
    }
    if let Some(record) = read_record(&plan.folder)
        && record.sha256 == a.sha256
        && let Ok(mut program) = File::open(&plan.program)
        && sha256_file(&mut program)? == record.program_sha256
    {
        return Ok(record.sha256);
    }
    // Our own names: another install (or another daemon on this config
    // folder) can't swap the archive between the check and the unpacking.
    let mut archive = tempfile::Builder::new()
        .prefix("download-")
        .suffix(".tar.gz")
        .tempfile_in(&plan.folder)?;
    let mut curl = Command::new("curl");
    curl.args(curl_args(&a.url, archive.path(), protocols));
    let out = run_bounded(curl, "curl", Duration::from_secs(20 * 60))?;
    ensure!(
        out.status.success(),
        "the download failed: {}",
        clean(out.stderr.lines().last().unwrap_or("curl failed"))
    );
    let got = sha256_file(archive.as_file_mut())?;
    ensure!(
        got == a.sha256,
        "the download's SHA-256 is {got}, not the pinned {}: nothing was installed",
        a.sha256
    );
    let unpacked = tempfile::Builder::new()
        .prefix("unpack-")
        .tempdir_in(&plan.folder)?;
    let mut tar = Command::new("tar");
    tar.args(tar_args(archive.path(), unpacked.path(), &a.member))
        .env_remove("TAR_OPTIONS");
    let out = run_bounded(tar, "tar", Duration::from_secs(5 * 60))?;
    drop(archive);
    ensure!(
        out.status.success(),
        "unpacking failed: {}",
        clean(out.stderr.lines().last().unwrap_or("tar failed"))
    );
    let member = unpacked.path().join(&a.member);
    let meta = fs::symlink_metadata(&member)
        .with_context(|| format!("{} is not in the archive", a.member))?;
    ensure!(meta.is_file(), "{} in the archive is not a file", a.member);
    fs::set_permissions(&member, fs::Permissions::from_mode(0o700))?;
    let program_sha256 = sha256_file(&mut File::open(&member)?)?;
    fs::rename(&member, &plan.program)?;
    let record = Record {
        package: a.package.clone(),
        version: a.version.clone(),
        url: a.url.clone(),
        sha256: got.clone(),
        program_sha256,
        installed_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    };
    write_private(
        &plan.folder.join("install.json"),
        &serde_json::to_vec_pretty(&record)?,
    )?;
    Ok(got)
}

fn curl_args(url: &str, archive: &Path, protocols: &str) -> Vec<String> {
    [
        "-q",
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        protocols,
        "--proto-redir",
        protocols,
        "--max-filesize",
        "500000000",
        "--output",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([archive.display().to_string(), "--".into(), url.into()])
    .collect()
}

fn tar_args(archive: &Path, folder: &Path, member: &str) -> Vec<String> {
    vec![
        "--extract".into(),
        "--gzip".into(),
        "--no-same-owner".into(),
        "--no-same-permissions".into(),
        "--file".into(),
        archive.display().to_string(),
        "--directory".into(),
        folder.display().to_string(),
        "--".into(),
        member.into(),
    ]
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

/// The fields of a `provider_install` request.
pub(crate) struct InstallAsk {
    pub package: String,
    pub runtime: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
}

impl Server {
    fn providers_dir(&self) -> PathBuf {
        self.config_file.with_file_name("providers")
    }

    /// The plan for `ask`, or why there is none.
    pub(crate) fn install_plan(&self, ask: &InstallAsk) -> Result<Plan> {
        let Some(artifact) = self
            .installer
            .catalog
            .iter()
            .find(|a| a.package == ask.package)
        else {
            bail!(
                "'{}' is not on the vetted list for this machine",
                clean(&ask.package)
            );
        };
        let folder = self
            .providers_dir()
            .join(&artifact.package)
            .join(&artifact.version);
        let program = folder.join(&artifact.member);
        let archive = folder.join("download-XXXXXX.tar.gz");
        let mut preset_command = vec![program.display().to_string()];
        preset_command.extend(artifact.args.iter().cloned());
        let mut notes = Vec::new();
        let runtime = match ask.runtime.as_deref() {
            None => None,
            Some(runtime) => {
                let model = ask.model.as_deref().unwrap_or_default();
                ensure!(runtime_model(model), "pick a model of the runtime");
                let (key, title, base_url) = match runtime {
                    "ollama" => (
                        "ollama",
                        "Ollama",
                        format!("http://{}/v1", self.installer.ollama),
                    ),
                    "lmstudio" => (
                        "lmstudio",
                        "LM Studio",
                        format!("http://{}/v1", self.installer.lmstudio),
                    ),
                    "openai" => {
                        let url = ask.base_url.clone().unwrap_or_default();
                        ensure!(
                            base_url_ok(&url),
                            "the base URL is http(s)://host[:port]/path, without a password"
                        );
                        ("custom", "OpenAI-compatible", url)
                    }
                    _ => bail!("the runtime is ollama, lmstudio or openai"),
                };
                if let Some(rest) = base_url.strip_prefix("http://") {
                    let host = rest.split('/').next().unwrap_or_default();
                    let local = runtime_addr(host).is_some_and(|a| a.ip().is_loopback());
                    notes.push(if local {
                        format!("{} prompts and the code it reads go to {base_url} on this machine, unencrypted.", artifact.name)
                    } else {
                        format!("{} prompts and the code it reads go to {base_url} on another machine, unencrypted.", artifact.name)
                    });
                }
                Some((key, title, base_url, model.to_owned()))
            }
        };
        let file = self.providers_dir().join(&artifact.package).join(format!(
            "{}.json",
            ask.runtime.as_deref().unwrap_or("perch")
        ));
        let content = opencode_config(
            runtime
                .as_ref()
                .map(|(k, t, u, m)| (*k, *t, u.as_str(), m.as_str())),
        );
        notes.push(format!(
            "{} asks before edits, commands and web fetches; OPENCODE_CONFIG is merged with its own global and project config.",
            artifact.name
        ));
        let preset = format!("{}-agent", artifact.package);
        if let Some(old) = self.cfg.presets.iter().find(|p| p.name == preset) {
            notes.push(format!(
                "Replaces preset {preset}, which runs `{}` now.",
                clean(&old.command.join(" "))
            ));
        }
        let agent_config = Some((file, content));
        Ok(Plan {
            artifact: artifact.clone(),
            commands: vec![
                [String::from("curl")]
                    .into_iter()
                    .chain(curl_args(&artifact.url, &archive, self.installer.protocols))
                    .collect(),
                vec![
                    "sha256sum".into(),
                    archive.display().to_string(),
                    format!("(must be {})", artifact.sha256),
                ],
                [String::from("tar")]
                    .into_iter()
                    .chain(tar_args(
                        &archive,
                        &folder.join("unpack-XXXXXX"),
                        &artifact.member,
                    ))
                    .collect(),
                vec![
                    "mv".into(),
                    folder
                        .join("unpack-XXXXXX")
                        .join(&artifact.member)
                        .display()
                        .to_string(),
                    program.display().to_string(),
                ],
            ],
            folder,
            program,
            preset,
            preset_command,
            agent_config,
            notes,
        })
    }

    /// `provider_suggest` (#79): runtimes and CLIs found here, and what fits.
    pub(super) fn provider_suggest(&mut self, client: ClientId, id: u64) {
        let refused = if self.client_in_pane(client) {
            Some(IN_PANE)
        } else if self.installer.probing.swap(true, Ordering::SeqCst) {
            Some("a provider check is already running")
        } else {
            None
        };
        if let Some(error) = refused {
            return self.send_to(
                client,
                ServerMsg::Reply {
                    id,
                    result: Ok(json!({"ok": false, "error": error})),
                },
            );
        }
        let probing = self.installer.probing.clone();
        let hosts = [
            ("ollama", self.installer.ollama.clone()),
            ("lmstudio", self.installer.lmstudio.clone()),
        ];
        let catalog = self.installer.catalog.clone();
        let dir = self.providers_dir();
        let cli = |name: &str| {
            self.cfg.presets.iter().any(|p| {
                p.agent.as_deref() == Some(name)
                    && !p.disabled
                    && super::setup::program(p).is_some()
            })
        };
        let clis = json!({"claude": cli("claude"), "codex": cli("codex")});
        let events = self.events.clone();
        thread::spawn(move || {
            let found: Vec<Value> = thread::scope(|scope| {
                let probes: Vec<_> = hosts
                    .iter()
                    .map(|(id, host)| scope.spawn(move || runtime(id, host)))
                    .collect();
                probes
                    .into_iter()
                    .filter_map(|p| p.join().ok().flatten())
                    .collect()
            });
            probing.store(false, Ordering::SeqCst);
            let local = found.iter().find(|r| {
                r["local"] == true && r["models"].as_array().is_some_and(|m| !m.is_empty())
            });
            let packages: Vec<Value> = catalog
                .iter()
                .map(|a| {
                    let folder = dir.join(&a.package).join(&a.version);
                    let installed = read_record(&folder)
                        .filter(|r| r.sha256 == a.sha256)
                        .map(|r| json!({"version": r.version, "sha256": r.sha256}));
                    let reason = match local {
                        Some(r) => format!(
                            "Free and local: runs {} from {} on this machine.",
                            r["models"][0].as_str().unwrap_or_default(),
                            r["name"].as_str().unwrap_or_default()
                        ),
                        None => {
                            "Free and open source; works with a local runtime or your own API key."
                                .into()
                        }
                    };
                    json!({
                        "package": a.package,
                        "name": a.name,
                        "version": a.version,
                        "url": a.url,
                        "sha256": a.sha256,
                        "installed": installed,
                        "suggested": local.is_some(),
                        "runtime": local.map(|r| r["id"].clone()),
                        "model": local.map(|r| r["models"][0].clone()),
                        "reason": reason,
                    })
                })
                .collect();
            let response =
                json!({"ok": true, "runtimes": found, "packages": packages, "clis": clis});
            let _ = events.send(ServerEvent::SetupDone(client, id, response));
        });
    }

    /// `provider_install` (#79): without `confirm` the plan; with the plan's
    /// hash, the install on a worker thread.
    pub(super) fn provider_install(
        &mut self,
        client: ClientId,
        id: u64,
        ask: InstallAsk,
        confirm: Option<String>,
    ) {
        let reply = |server: &mut Server, value: Value| {
            server.send_to(
                client,
                ServerMsg::Reply {
                    id,
                    result: Ok(value),
                },
            )
        };
        if self.client_in_pane(client) {
            return reply(self, json!({"ok": false, "error": IN_PANE}));
        }
        let plan = match self.install_plan(&ask) {
            Ok(plan) => plan,
            Err(e) => return reply(self, json!({"ok": false, "error": format!("{e:#}")})),
        };
        let hash = match plan.confirm() {
            Ok(hash) => hash,
            Err(e) => return reply(self, json!({"ok": false, "error": format!("{e:#}")})),
        };
        let Some(confirm) = confirm else {
            return reply(self, json!({"ok": true, "plan": plan, "confirm": hash}));
        };
        if confirm != hash {
            return reply(
                self,
                json!({"ok": false, "error": "the plan changed since it was shown: review it again"}),
            );
        }
        if self.installer.busy.swap(true, Ordering::SeqCst) {
            return reply(
                self,
                json!({"ok": false, "error": "an install is already running"}),
            );
        }
        let events = self.events.clone();
        let busy = self.installer.busy.clone();
        let protocols = self.installer.protocols;
        thread::spawn(move || {
            let result = fetch(&plan, protocols).map_err(|e| format!("{e:#}"));
            busy.store(false, Ordering::SeqCst);
            let _ = events.send(ServerEvent::ProviderFetched(
                client,
                id,
                Box::new(plan),
                result,
            ));
        });
    }

    /// The download is checked and unpacked: write the agent config and the
    /// preset, then answer.
    pub(super) fn provider_fetched(
        &mut self,
        client: ClientId,
        id: u64,
        plan: &Plan,
        result: Result<String, String>,
    ) {
        let value = match result.and_then(|sha| {
            self.install_preset(plan)
                .map(|()| sha)
                .map_err(|e| format!("{e:#}"))
        }) {
            Ok(sha256) => json!({
                "ok": true,
                "preset": plan.preset,
                "version": plan.artifact.version,
                "sha256": sha256,
                "folder": plan.folder,
            }),
            Err(error) => json!({"ok": false, "error": error}),
        };
        if self.has_client(client) {
            self.send_to(
                client,
                ServerMsg::Reply {
                    id,
                    result: Ok(value),
                },
            );
        }
    }

    pub(crate) fn install_preset(&mut self, plan: &Plan) -> Result<()> {
        let mut env_path = None;
        if let Some((file, content)) = &plan.agent_config {
            write_private(file, &serde_json::to_vec_pretty(content)?)?;
            env_path = Some(file.display().to_string());
        }
        let _config = crate::config::config_write_lock();
        let mut cfg = self.read_config_file()?;
        let index = match cfg.presets.iter().position(|p| p.name == plan.preset) {
            Some(index) => index,
            None => {
                cfg.presets.push(Preset {
                    name: plan.preset.clone(),
                    agent: Some("acp".into()),
                    permission_mode: Some("default".into()),
                    ..Preset::default()
                });
                cfg.presets.len() - 1
            }
        };
        let preset = &mut cfg.presets[index];
        ensure!(
            preset.agent.as_deref() == Some("acp"),
            "preset '{}' is not an ACP agent: rename it first",
            plan.preset
        );
        preset.command = plan.preset_command.clone();
        preset.disabled = false;
        match env_path {
            Some(path) => {
                preset.env.insert("OPENCODE_CONFIG".into(), path);
            }
            None => {
                preset.env.remove("OPENCODE_CONFIG");
            }
        }
        let private = cfg.presets.iter().any(|p| !p.env.is_empty());
        let private = private || cfg.notify.ntfy_token.is_some();
        cfg.save_to_mode(&self.config_file, private)?;
        self.update_config(cfg);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;
    use crate::server::agent_panes::tests::Harness;

    /// A fake package: a tarball holding `opencode`, a script that prints
    /// its version.
    fn package(h: &Harness) -> Artifact {
        let src = h.dir.join("pkg");
        fs::create_dir_all(&src).unwrap();
        let program = src.join("opencode");
        fs::write(&program, "#!/bin/sh\necho 9.9.9\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(src.join("evil"), "not taken").unwrap();
        let tarball = h.dir.join("opencode.tar.gz");
        let ok = Command::new("tar")
            .args([
                "-czf",
                tarball.to_str().unwrap(),
                "-C",
                src.to_str().unwrap(),
                "opencode",
                "evil",
            ])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let sha = hex(&Sha256::digest(fs::read(&tarball).unwrap()));
        Artifact {
            package: "opencode".into(),
            name: "OpenCode".into(),
            version: "9.9.9".into(),
            url: format!("file://{}", tarball.display()),
            sha256: sha,
            member: "opencode".into(),
            args: vec!["acp".into()],
            config: "opencode".into(),
        }
    }

    fn harness(name: &str) -> (Harness, Artifact) {
        let mut h = Harness::new(name);
        let a = package(&h);
        h.server.installer.catalog = vec![a.clone()];
        h.server.installer.protocols = "=file";
        (h, a)
    }

    fn ask(runtime: Option<&str>, model: Option<&str>) -> InstallAsk {
        InstallAsk {
            package: "opencode".into(),
            runtime: runtime.map(Into::into),
            model: model.map(Into::into),
            base_url: None,
        }
    }

    /// A fake Ollama answering `/api/tags` once per connection.
    fn fake_ollama() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        thread::spawn(move || {
            for stream in listener.incoming().flatten().take(8) {
                let mut stream = stream;
                let mut seen = Vec::new();
                let mut buf = [0u8; 1024];
                while !seen.ends_with(b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let body = r#"{"models":[{"name":"qwen3:8b"},{"name":"bad name; rm"}]}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        host
    }

    #[test]
    fn ollama_is_found_and_opencode_suggested_with_its_model() {
        let (mut h, _) = harness("install-suggest");
        h.server.installer.ollama = fake_ollama();
        let port = runtime_addr(&h.server.installer.ollama).unwrap().port();
        assert!(trusted_listener(port), "our own listener is trusted");
        assert!(!trusted_listener(9), "no listener, nothing trusted");
        assert!(
            runtime_addr("ollama.example:11434").is_none(),
            "no DNS lookups"
        );
        // Nothing listens there.
        h.server.installer.lmstudio = "127.0.0.1:9".into();
        h.attach_as(3, false);
        h.server.provider_suggest(3, 5);
        let reply = loop {
            match h.rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                ServerEvent::SetupDone(3, 5, reply) => break reply,
                _ => continue,
            }
        };
        assert_eq!(reply["runtimes"][0]["id"], "ollama");
        assert_eq!(reply["runtimes"][0]["models"], json!(["qwen3:8b"]));
        assert_eq!(reply["runtimes"].as_array().unwrap().len(), 1);
        let pkg = &reply["packages"][0];
        assert_eq!(pkg["package"], "opencode");
        assert_eq!(pkg["suggested"], true);
        assert_eq!(pkg["model"], "qwen3:8b");
        assert!(pkg["installed"].is_null());
    }

    #[test]
    fn install_shows_the_plan_first_and_runs_only_that_plan() {
        let (mut h, a) = harness("install-plan");
        let plan = h
            .server
            .install_plan(&ask(Some("ollama"), Some("qwen3:8b")))
            .unwrap();
        assert!(
            plan.folder
                .starts_with(h.server.config_file.parent().unwrap())
        );
        assert_eq!(plan.commands[0][0], "curl");
        assert!(plan.commands[0].contains(&a.url));
        assert!(plan.commands[1].iter().any(|c| c.contains(&a.sha256)));
        assert_eq!(plan.preset_command[1], "acp");
        let other = h
            .server
            .install_plan(&ask(Some("ollama"), Some("llama3")))
            .unwrap();
        assert_ne!(plan.confirm().unwrap(), other.confirm().unwrap());
        // Nothing was written by planning.
        assert!(!plan.folder.exists());

        let sha = fetch(&plan, "=file").unwrap();
        assert_eq!(sha, a.sha256);
        assert_eq!(
            fs::read_to_string(&plan.program).unwrap(),
            "#!/bin/sh\necho 9.9.9\n"
        );
        assert!(
            !plan.folder.join("evil").exists(),
            "only the program is unpacked"
        );
        let left: Vec<_> = fs::read_dir(&plan.folder)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(
            left.len(),
            2,
            "only the program and its record stay: {left:?}"
        );
        let record = read_record(&plan.folder).unwrap();
        assert_eq!(
            record.program_sha256,
            hex(&Sha256::digest(fs::read(&plan.program).unwrap()))
        );
        assert_eq!(record.sha256, a.sha256);
        assert_eq!(record.version, "9.9.9");
        let mode = fs::metadata(plan.folder.join("install.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);

        h.server.install_preset(&plan).unwrap();
        let preset = h
            .server
            .cfg
            .presets
            .iter()
            .find(|p| p.name == "opencode-agent")
            .unwrap();
        assert_eq!(preset.command, plan.preset_command);
        assert_eq!(preset.agent.as_deref(), Some("acp"));
        let file = &plan.agent_config.as_ref().unwrap().0;
        assert_eq!(preset.env["OPENCODE_CONFIG"], file.display().to_string());
        let written: Value = serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap();
        assert_eq!(written["model"], "ollama/qwen3:8b");
        assert_eq!(written["permission"]["bash"], "ask");
        assert!(plan.notes.iter().any(|n| n.contains("unencrypted")));
        let again = h
            .server
            .install_plan(&ask(Some("ollama"), Some("qwen3:8b")))
            .unwrap();
        assert!(
            again
                .notes
                .iter()
                .any(|n| n.contains("Replaces preset opencode-agent"))
        );

        // A changed program is not reused: it is fetched and checked again.
        fs::write(&plan.program, "#!/bin/sh\necho planted\n").unwrap();
        fetch(&plan, "=file").unwrap();
        assert_eq!(
            fs::read_to_string(&plan.program).unwrap(),
            "#!/bin/sh\necho 9.9.9\n"
        );
        // A folder others can write to is refused.
        fs::set_permissions(&plan.folder, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            fetch(&plan, "=file")
                .unwrap_err()
                .to_string()
                .contains("not a private folder")
        );
        assert_eq!(
            written["provider"]["ollama"]["options"]["baseURL"],
            format!("http://{}/v1", h.server.installer.ollama)
        );
        let on_disk = fs::read_to_string(&h.server.config_file).unwrap();
        assert!(on_disk.contains("opencode-agent"));
    }

    #[test]
    fn a_wrong_hash_installs_nothing() {
        let (mut h, mut a) = harness("install-bad-hash");
        a.sha256 = "0".repeat(64);
        h.server.installer.catalog = vec![a];
        let plan = h.server.install_plan(&ask(None, None)).unwrap();
        let error = fetch(&plan, "=file").unwrap_err().to_string();
        assert!(error.contains("not the pinned"), "{error}");
        assert!(!plan.program.exists());
        assert_eq!(
            fs::read_dir(&plan.folder).unwrap().count(),
            0,
            "no archive left"
        );
        assert!(read_record(&plan.folder).is_none());
    }

    #[test]
    fn the_real_list_only_takes_https_and_pins_every_build() {
        let installer = Installer::default();
        assert_eq!(installer.protocols, "=https");
        for (_, _, version, _, url, sha) in VETTED {
            assert!(url.starts_with("https://") && url.contains(version));
            assert_eq!(sha.len(), 64);
            assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));
        }
        // A file:// URL is refused by curl's protocol list.
        let (h, a) = harness("install-https-only");
        let mut plan = h.server.install_plan(&ask(None, None)).unwrap();
        plan.artifact = a;
        assert!(fetch(&plan, "=https").is_err());
        assert!(!plan.program.exists());
    }

    #[test]
    fn install_is_refused_in_a_pane_and_needs_the_plans_hash() {
        let (mut h, _) = harness("install-confirm");
        h.attach_as(4, true);
        h.server.provider_install(4, 1, ask(None, None), None);
        assert!(!h.server.installer.busy.load(Ordering::SeqCst));
        assert!(
            crate::proto::Request::ProviderInstall {
                package: "opencode".into(),
                runtime: None,
                model: None,
                base_url: None,
                confirm: None,
            }
            .refused_in_pane()
        );
        assert!(crate::proto::Request::ProviderSuggest.refused_in_pane());
        h.attach_as(5, false);
        h.server
            .provider_install(5, 2, ask(None, None), Some("0".repeat(64)));
        assert!(!h.server.installer.busy.load(Ordering::SeqCst));
        let plan = h.server.install_plan(&ask(None, None)).unwrap();
        assert!(!plan.folder.exists(), "a wrong confirm downloads nothing");
        // Bad runtimes, models and URLs are refused while planning.
        for bad in [
            ask(Some("ollama"), Some("x; rm -rf")),
            ask(Some("other"), Some("m")),
            InstallAsk {
                base_url: Some("http://user:pw@host/v1".into()),
                ..ask(Some("openai"), Some("m"))
            },
            InstallAsk {
                package: "curl-sh".into(),
                ..ask(None, None)
            },
        ] {
            assert!(h.server.install_plan(&bad).is_err());
        }
    }
}

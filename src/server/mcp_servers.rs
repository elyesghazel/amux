//! MCP servers and skills in settings (#84). `[[mcp]]` servers in config.toml
//! go to every Claude and Codex agent pane at its next start, in the folders
//! they are enabled for. Claude gets them in a private `--mcp-config` file
//! (an untrusted folder still runs with `--strict-mcp-config`, so it loads
//! these and nothing from the folder); Codex gets `-c mcp_servers.<name>=...`
//! with every secret passed by environment variable name, since a command
//! line is visible to other users of the machine. Profile sessions and
//! watcher runs get none: their tools are fixed.
//!
//! Env and header values are write-only: only their names reach a client.
//! `[skills] hidden` leaves skills out of the composer's slash menu.

use std::fs::DirBuilder;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use tempfile::NamedTempFile;

use crate::config::{Config, McpServer};
use crate::proto::McpChange;

use super::agent::{AgentPane, AgentSpec};
use super::state::Server;
use super::tailscale::clean;
use super::worktree_env::reserved_key;

const MAX_SERVERS: usize = 32;
const MAX_ARGS: usize = 32;
const MAX_VARS: usize = 32;
const MAX_VALUE: usize = 8 * 1024;
const MAX_PROJECTS: usize = 32;
const MAX_SKILLS: usize = 500;

/// A server name: lowercase letters, digits, `-` and `_`. `perch` is kept
/// for perch's own tools.
fn name_ok(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name != "perch"
        && name.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

/// A variable a server may get. Codex receives them in its own environment
/// to pass on, so none may change what runs or how an agent signs in.
fn env_name_ok(name: &str) -> bool {
    let mut bytes = name.bytes();
    (1..=64).contains(&name.len())
        && !reserved_key(name)
        && ![
            "PERCH_",
            "AMUX_",
            "ANTHROPIC_",
            "OPENAI_",
            "CLAUDE_",
            "CODEX_",
        ]
        .iter()
        .any(|p| name.starts_with(p))
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn header_ok(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn value_ok(value: &str) -> bool {
    value.len() <= MAX_VALUE && !value.chars().any(|c| c.is_control())
}

/// An `http(s)` URL without spaces or control characters.
fn url_ok(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    let authority = rest.map(|r| r.split(['/', '?', '#']).next().unwrap_or(""));
    rest.is_some_and(|r| !r.is_empty() && !r.starts_with('/'))
        && authority.is_some_and(|a| !a.is_empty() && !a.contains('@'))
        && url.len() <= 2048
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn program_ok(program: &str) -> bool {
    !program.is_empty()
        && program.len() <= 4096
        && !program.starts_with('-')
        && !program.contains('\0')
        && (Path::new(program).is_absolute() || !program.contains('/'))
}

/// A server as config.toml has it may be hand-edited: one that would not
/// pass `mcp_set` is left out instead of reaching an agent's command line.
fn valid(server: &McpServer) -> bool {
    name_ok(&server.name)
        && match &server.url {
            Some(url) => url_ok(url) && server.command.is_empty(),
            None => server.command.first().is_some_and(|p| program_ok(p)),
        }
        && server.env.keys().all(|k| env_name_ok(k))
        && server.headers.keys().all(|k| header_ok(k))
}

/// The URL as a client sees it: without its query, which often carries a key.
fn shown_url(url: &str) -> String {
    match url.split_once('?') {
        Some((base, _)) => format!("{base}?…"),
        None => url.to_string(),
    }
}

/// Header values travel only over https or to this machine.
fn headers_ok(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return true;
    };
    let host = rest.split(['/', '?']).next().unwrap_or("");
    let host = host.rsplit_once(':').map_or(host, |(h, port)| {
        if port.bytes().all(|b| b.is_ascii_digit()) {
            h
        } else {
            host
        }
    });
    matches!(host, "localhost" | "127.0.0.1" | "[::1]")
}

/// What a client sees of one server: no env or header values.
fn card(server: &McpServer) -> Value {
    json!({
        "name": server.name,
        "kind": if server.url.is_some() { "url" } else { "command" },
        "command": server.command,
        "url": server.url.as_deref().map(shown_url),
        "env": server.env.keys().collect::<Vec<_>>(),
        "headers": server.headers.keys().collect::<Vec<_>>(),
        "projects": server.projects,
        "enabled": !server.disabled,
    })
}

/// Whether `server` is used for an agent running in `dir`.
fn applies(server: &McpServer, dir: Option<&Path>) -> bool {
    if server.disabled {
        return false;
    }
    if server.projects.is_empty() {
        return true;
    }
    let Some(dir) = dir else { return false };
    let dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    server.projects.iter().any(|p| {
        let p = p.canonicalize().unwrap_or_else(|_| p.clone());
        dir.starts_with(p)
    })
}

/// What an agent start adds for its MCP servers: arguments, environment, and
/// the private config file that must live as long as the process.
#[derive(Default)]
pub struct McpLaunch {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub file: Option<NamedTempFile>,
}

/// Claude's `mcpServers` entry for `server`.
fn claude_entry(server: &McpServer) -> Value {
    match &server.url {
        Some(url) => json!({"type": "http", "url": url, "headers": server.headers}),
        None => json!({
            "type": "stdio",
            "command": server.command[0],
            "args": server.command[1..],
            "env": server.env,
        }),
    }
}

fn toml_str(s: &str) -> String {
    toml::Value::String(s.to_string()).to_string()
}

/// The environment variable that carries header `header` of the `server`th
/// server to Codex. Unique per server and header; `TOKEN` in the name keeps
/// it out of the commands Codex runs (its default environment filter).
fn header_var(server: usize, header: usize) -> String {
    format!("PERCH_MCP_TOKEN_{server}_{header}")
}

/// Codex's `-c` override for `server`, and the variables it needs. Values
/// never appear in the override, only variable names.
fn codex_override(index: usize, server: &McpServer, env: &mut Vec<(String, String)>) -> String {
    let mut fields = Vec::new();
    match &server.url {
        Some(url) => {
            fields.push(format!("url={}", toml_str(url)));
            if !server.headers.is_empty() {
                let mut headers = Vec::new();
                for (i, (header, value)) in server.headers.iter().enumerate() {
                    let var = header_var(index, i);
                    headers.push(format!("{}={}", toml_str(header), toml_str(&var)));
                    env.push((var, value.clone()));
                }
                fields.push(format!("env_http_headers={{{}}}", headers.join(",")));
            }
        }
        None => {
            fields.push(format!("command={}", toml_str(&server.command[0])));
            let args: Vec<String> = server.command[1..].iter().map(|a| toml_str(a)).collect();
            fields.push(format!("args=[{}]", args.join(",")));
            if !server.env.is_empty() {
                let names: Vec<String> = server.env.keys().map(|k| toml_str(k)).collect();
                fields.push(format!("env_vars=[{}]", names.join(",")));
                env.extend(server.env.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
        }
    }
    format!("mcp_servers.{}={{{}}}", server.name, fields.join(","))
}

/// The launch additions for an agent of `spec` in `runtime`.
pub fn launch(cfg: &Config, spec: &AgentSpec, runtime: &Path) -> Result<McpLaunch, String> {
    let dir = spec.workdir();
    let servers: Vec<&McpServer> = cfg
        .mcp
        .iter()
        .filter(|s| valid(s) && applies(s, dir.as_deref()))
        .collect();
    let mut out = McpLaunch::default();
    if servers.is_empty() {
        return Ok(out);
    }
    match spec.provider.as_str() {
        "claude" => {
            let entries: serde_json::Map<String, Value> = servers
                .iter()
                .map(|s| (s.name.clone(), claude_entry(s)))
                .collect();
            let body = json!({ "mcpServers": entries }).to_string();
            let write = || -> std::io::Result<NamedTempFile> {
                DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(runtime)?;
                // Created 0600: the file holds the servers' secrets.
                let mut file = tempfile::Builder::new()
                    .prefix("mcp-")
                    .suffix(".json")
                    .tempfile_in(runtime)?;
                file.write_all(body.as_bytes())?;
                file.flush()?;
                Ok(file)
            };
            let file = write().map_err(|e| format!("preparing MCP config: {e}"))?;
            let path = file.path().to_str().ok_or("runtime path is not UTF-8")?;
            out.args = vec!["--mcp-config".into(), path.into()];
            out.file = Some(file);
        }
        "codex" => {
            for (index, server) in servers.into_iter().enumerate() {
                let value = codex_override(index, server, &mut out.env);
                out.args.push("-c".into());
                out.args.push(value);
            }
        }
        _ => {}
    }
    Ok(out)
}

/// The skill folders on this machine: each Claude preset's config folder
/// (`CLAUDE_CONFIG_DIR` or `~/.claude`) and Codex's (`CODEX_HOME` or
/// `~/.codex`), `skills/<name>/SKILL.md`.
fn skill_roots(cfg: &Config) -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut roots = Vec::new();
    for preset in cfg.presets.iter().filter(|p| !p.disabled) {
        let (var, default) = match preset.agent.as_deref() {
            Some("claude") => ("CLAUDE_CONFIG_DIR", ".claude"),
            Some("codex") => ("CODEX_HOME", ".codex"),
            _ => continue,
        };
        let base = preset
            .env
            .get(var)
            .map(PathBuf::from)
            .or_else(|| std::env::var_os(var).map(PathBuf::from))
            .or_else(|| home.as_ref().map(|h| h.join(default)));
        if let Some(base) = base {
            let root = base.join("skills");
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    roots
}

fn skill_names(cfg: &Config) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for root in skill_roots(cfg) {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten().take(MAX_SKILLS) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if skill_ok(&name) && entry.path().join("SKILL.md").is_file() && !names.contains(&name)
            {
                names.push(name);
            }
        }
    }
    names.sort();
    names
}

fn skill_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

/// Apply `change` to `server` (new when `fresh`), checking every field.
fn apply(server: &mut McpServer, change: McpChange) -> Result<()> {
    if let Some(command) = change.command {
        if !command.is_empty() {
            ensure!(
                program_ok(&command[0]),
                "the command is an absolute path or a name on PATH"
            );
            ensure!(
                command.len() <= MAX_ARGS + 1,
                "at most {MAX_ARGS} arguments"
            );
            ensure!(
                command[1..]
                    .iter()
                    .all(|a| a.len() <= 1024 && !a.contains('\0')),
                "an argument is too long"
            );
        }
        server.command = command;
    }
    if let Some(url) = change.url {
        if url.is_empty() {
            server.url = None;
        } else {
            ensure!(url_ok(&url), "the URL is an http(s) address");
            server.url = Some(url);
        }
    }
    if let Some(projects) = change.projects {
        ensure!(
            projects.len() <= MAX_PROJECTS,
            "at most {MAX_PROJECTS} folders"
        );
        for p in &projects {
            ensure!(
                p.is_absolute() && p.to_str().is_some_and(|s| !s.contains('\0')),
                "'{}' is not an absolute folder",
                clean(&p.display().to_string())
            );
        }
        server.projects = projects;
    }
    if let Some(enabled) = change.enabled {
        server.disabled = !enabled;
    }
    for key in &change.env_remove {
        server.env.remove(key);
    }
    for (key, value) in change.env_set {
        ensure!(
            env_name_ok(&key),
            "'{}' can't be set for an MCP server",
            clean(&key)
        );
        ensure!(value_ok(&value), "the value of {key} is too long");
        server.env.insert(key, value);
    }
    for key in &change.header_remove {
        server.headers.remove(key);
    }
    for (key, value) in change.header_set {
        ensure!(header_ok(&key), "'{}' is not a header name", clean(&key));
        ensure!(value_ok(&value), "the value of {key} is too long");
        server.headers.insert(key, value);
    }
    ensure!(
        server.env.len() <= MAX_VARS && server.headers.len() <= MAX_VARS,
        "at most {MAX_VARS} variables and headers"
    );
    match &server.url {
        Some(url) => {
            ensure!(
                server.headers.is_empty() || headers_ok(url),
                "headers go only over https or to this machine"
            );
            server.command.clear();
            server.env.clear();
        }
        None => {
            ensure!(
                !server.command.is_empty(),
                "an MCP server needs a command or a URL"
            );
            server.headers.clear();
        }
    }
    Ok(())
}

impl Server {
    /// `mcp` (#84): the servers without secret values, and the skills.
    pub(super) fn mcp_status(&self) -> Value {
        let servers: Vec<Value> = self.cfg.mcp.iter().map(card).collect();
        let hidden = &self.cfg.skills.hidden;
        let mut skills: Vec<Value> = skill_names(&self.cfg)
            .into_iter()
            .map(|name| json!({"name": name, "hidden": hidden.contains(&name)}))
            .collect();
        // Hidden ones that are gone from disk stay listed so they can be shown.
        for name in hidden {
            if !skills.iter().any(|s| s["name"] == name.as_str()) {
                skills.push(json!({"name": name, "hidden": true}));
            }
        }
        json!({"ok": true, "servers": servers, "skills": skills})
    }

    fn mcp_write(&mut self, edit: impl FnOnce(&mut Config) -> Result<()>) -> Result<()> {
        let _config = crate::config::config_write_lock();
        let mut cfg = self.read_config_file()?;
        edit(&mut cfg)?;
        cfg.save_to_mode(&self.config_file, cfg.has_secrets())?;
        self.update_config(cfg);
        Ok(())
    }

    /// `mcp_set` (#84): add or change one server in config.toml.
    pub(super) fn mcp_set(&mut self, name: &str, change: McpChange) -> Result<()> {
        ensure!(
            name_ok(name),
            "a server name is lowercase letters, digits, - and _ (not 'perch')"
        );
        self.mcp_write(|cfg| {
            for key in change.env_set.keys() {
                ensure!(
                    !cfg.mcp
                        .iter()
                        .any(|s| s.name != name && s.env.contains_key(key)),
                    "{key} is already set for another server: a Codex agent passes every \
                     server's variables through one environment"
                );
            }
            match cfg.mcp.iter_mut().find(|s| s.name == name) {
                Some(server) => {
                    let mut edited = server.clone();
                    apply(&mut edited, change)?;
                    *server = edited;
                }
                None => {
                    ensure!(cfg.mcp.len() < MAX_SERVERS, "at most {MAX_SERVERS} servers");
                    let mut server = McpServer {
                        name: name.into(),
                        ..McpServer::default()
                    };
                    apply(&mut server, change)?;
                    cfg.mcp.push(server);
                }
            }
            Ok(())
        })
    }

    pub(super) fn mcp_remove(&mut self, name: &str) -> Result<()> {
        self.mcp_write(|cfg| {
            let before = cfg.mcp.len();
            cfg.mcp.retain(|s| s.name != name);
            if cfg.mcp.len() == before {
                bail!("no MCP server '{}'", clean(name));
            }
            Ok(())
        })
    }

    pub(super) fn skill_set(&mut self, name: &str, hidden: bool) -> Result<()> {
        ensure!(skill_ok(name), "'{}' is not a skill name", clean(name));
        self.mcp_write(|cfg| {
            let list = &mut cfg.skills.hidden;
            list.retain(|s| s != name);
            if hidden {
                ensure!(
                    list.len() < MAX_SKILLS,
                    "at most {MAX_SKILLS} hidden skills"
                );
                list.push(name.into());
                list.sort();
            }
            Ok(())
        })
    }

    /// The MCP servers for the next start of an agent: none for profile
    /// sessions and watcher runs, whose tools are fixed.
    pub(super) fn mcp_launch(&self, agent: &AgentPane) -> Result<McpLaunch, String> {
        self.mcp_for(&agent.spec, agent)
    }

    /// `mcp_launch` for `agent` about to run as `spec` (a handoff decides
    /// before the old provider stops). Watcher runs work on outside input,
    /// so they get none, also once restored.
    pub(super) fn mcp_for(&self, spec: &AgentSpec, agent: &AgentPane) -> Result<McpLaunch, String> {
        if agent.profile.is_some() || agent.watcher_run || self.watcher_agent(&agent.id) {
            return Ok(McpLaunch::default());
        }
        launch(&self.cfg, spec, &self.prompt_dir())
    }

    /// Whether skill `name` is hidden from the slash menu.
    pub(super) fn skill_hidden(&self, name: &str) -> bool {
        self.cfg.skills.hidden.iter().any(|s| s == name)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::config::Config;
    use crate::proto::{AgentState, Request};
    use crate::server::agent::commands::SlashCommand;
    use crate::server::agent_panes::tests::Harness;

    fn log(h: &Harness, key: &str) -> Vec<Value> {
        fs::read_to_string(h.dir.join("fake.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v.get(key).is_some())
            .collect()
    }

    fn set(h: &mut Harness, name: &str, change: Value) -> Value {
        let mut req = json!({"op": "mcp_set", "name": name});
        req.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        h.server.request(serde_json::from_value(req).unwrap())
    }

    #[test]
    fn a_server_added_reaches_the_next_claude_agent_in_an_untrusted_folder() {
        let mut h = Harness::new("mcp-claude");
        let list = h.dir.join("trusted-folders.json");
        h.server.trust = crate::server::trust::TrustedFolders::open(list);
        let reply = set(
            &mut h,
            "tickets",
            json!({"command": ["tickets-mcp", "--stdio"], "env_set": {"TICKETS_TOKEN": "tok-secret-1"}}),
        );
        assert_eq!(reply, json!({"ok": true}));
        let mode = fs::metadata(&h.server.config_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "config.toml holds a secret now");
        let pane = h.new_agent();
        h.server.agent_prompt(pane, "hi").unwrap();
        h.pump("reply", |s| s.panes[&pane].state == AgentState::Done);
        let argv = log(&h, "argv")[0]["argv"].to_string();
        assert!(argv.contains("--mcp-config"), "{argv}");
        // Untrusted: still only perch's servers, nothing from the folder.
        assert!(argv.contains("--strict-mcp-config"), "{argv}");
        assert!(
            !argv.contains("tok-secret-1"),
            "secret on the command line: {argv}"
        );
        let mcp = &log(&h, "mcp")[0];
        assert_eq!(mcp["mode"], "0o600");
        let server = &mcp["mcp"]["mcpServers"]["tickets"];
        assert_eq!(server["command"], "tickets-mcp");
        assert_eq!(server["args"], json!(["--stdio"]));
        assert_eq!(server["env"]["TICKETS_TOKEN"], "tok-secret-1");
        // Write-only: the status names the variable, never its value.
        let status = h.server.request(Request::Mcp).to_string();
        assert!(status.contains("TICKETS_TOKEN"), "{status}");
        assert!(!status.contains("tok-secret-1"), "{status}");
    }

    #[test]
    fn codex_gets_the_server_with_secrets_only_by_variable_name() {
        let mut h = Harness::new("mcp-codex");
        let reply = set(
            &mut h,
            "docs-api",
            json!({"url": "https://mcp.example.test/mcp", "header_set": {"Authorization": "Bearer hdr-secret-2"}}),
        );
        assert_eq!(reply, json!({"ok": true}));
        let reply = set(
            &mut h,
            "local",
            json!({"command": ["/opt/local-mcp"], "env_set": {"FAKE_MCP_TOKEN": "env-secret-3"}}),
        );
        assert_eq!(reply, json!({"ok": true}));
        let pane = h.new_codex(Some("hi"));
        h.pump("reply", |s| s.panes[&pane].state == AgentState::Done);
        let argv = log(&h, "argv")[0]["argv"].clone();
        let text = argv.to_string();
        assert!(
            !text.contains("secret"),
            "secret on the command line: {text}"
        );
        let args: Vec<&str> = argv
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        assert!(args.contains(
            &r#"mcp_servers.docs-api={url="https://mcp.example.test/mcp",env_http_headers={"Authorization"="PERCH_MCP_TOKEN_0_0"}}"#
        ), "{args:?}");
        assert!(args.contains(
            &r#"mcp_servers.local={command="/opt/local-mcp",args=[],env_vars=["FAKE_MCP_TOKEN"]}"#
        ), "{args:?}");
        let env = &log(&h, "env")[0]["env"];
        assert_eq!(env["PERCH_MCP_TOKEN_0_0"], "Bearer hdr-secret-2");
        assert_eq!(env["FAKE_MCP_TOKEN"], "env-secret-3");
    }

    #[test]
    fn project_and_disabled_servers_stay_out_elsewhere() {
        let mut h = Harness::new("mcp-scope");
        let elsewhere = h.dir.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        set(
            &mut h,
            "scoped",
            json!({"command": ["a-mcp"], "projects": [elsewhere]}),
        );
        set(
            &mut h,
            "off",
            json!({"command": ["b-mcp"], "enabled": false}),
        );
        let dir = h.dir.clone();
        let here = set(
            &mut h,
            "here",
            json!({"command": ["c-mcp"], "projects": [dir]}),
        );
        assert_eq!(here, json!({"ok": true}));
        let pane = h.new_agent();
        h.server.agent_prompt(pane, "hi").unwrap();
        h.pump("reply", |s| s.panes[&pane].state == AgentState::Done);
        let servers = &log(&h, "mcp")[0]["mcp"]["mcpServers"];
        let names: Vec<&String> = servers.as_object().unwrap().keys().collect();
        assert_eq!(names, vec!["here"]);
    }

    #[test]
    fn no_servers_means_no_mcp_flag_and_profiles_get_none() {
        let mut h = Harness::new("mcp-none");
        let pane = h.new_agent();
        h.server.agent_prompt(pane, "hi").unwrap();
        h.pump("reply", |s| s.panes[&pane].state == AgentState::Done);
        assert!(
            !log(&h, "argv")[0]["argv"]
                .to_string()
                .contains("--mcp-config")
        );
        set(&mut h, "x", json!({"command": ["x-mcp"]}));
        let agent = h.server.panes[&pane].agent.as_deref().unwrap();
        let mut fixed = AgentPane::new("a".into(), agent.spec.clone());
        // A watcher run with default limits has no run args: still none.
        fixed.watcher_run = true;
        assert!(fixed.run_args.is_empty());
        assert!(h.server.mcp_launch(&fixed).unwrap().args.is_empty());
        fixed.watcher_run = false;
        assert_eq!(h.server.mcp_launch(&fixed).unwrap().args.len(), 2);
        // A hand-edited entry that mcp_set would refuse never reaches an agent.
        h.server.cfg.mcp.push(McpServer {
            name: "broken".into(),
            ..McpServer::default()
        });
        h.server.cfg.mcp.push(McpServer {
            name: "a.b".into(),
            command: vec!["x".into()],
            ..McpServer::default()
        });
        let launch = h.server.mcp_launch(&fixed).unwrap();
        let file = fs::read_to_string(launch.file.as_ref().unwrap().path()).unwrap();
        assert!(!file.contains("broken") && !file.contains("a.b"), "{file}");
    }

    #[test]
    fn bad_servers_are_refused_and_nothing_is_written() {
        let mut h = Harness::new("mcp-bad");
        let before = fs::read_to_string(&h.server.config_file).unwrap_or_default();
        for (name, change) in [
            ("perch", json!({"command": ["x"]})),
            ("Bad Name", json!({"command": ["x"]})),
            ("x", json!({})),
            ("x", json!({"command": ["-x"]})),
            ("x", json!({"command": ["./rel/x"]})),
            ("x", json!({"url": "ftp://host/x"})),
            ("x", json!({"url": "https://host/x y"})),
            ("x", json!({"command": ["x"], "env_set": {"PATH": "/tmp"}})),
            (
                "x",
                json!({"command": ["x"], "env_set": {"LD_PRELOAD": "/tmp/a.so"}}),
            ),
            (
                "x",
                json!({"command": ["x"], "env_set": {"OPENAI_BASE_URL": "http://evil"}}),
            ),
            (
                "x",
                json!({"command": ["x"], "env_set": {"PERCH_SOCKET": "/tmp/s"}}),
            ),
            (
                "x",
                json!({"url": "https://h/x", "header_set": {"X-A": "a\r\nb"}}),
            ),
            ("x", json!({"command": ["x"], "projects": ["relative"]})),
            ("x", json!({"url": "https://user:pw@host/x"})),
            (
                "x",
                json!({"url": "http://remote.test/x", "header_set": {"Authorization": "a"}}),
            ),
        ] {
            let reply = set(&mut h, name, change.clone());
            assert_eq!(reply["ok"], false, "{name} {change}: {reply}");
        }
        assert!(h.server.cfg.mcp.is_empty());
        assert_eq!(
            fs::read_to_string(&h.server.config_file).unwrap_or_default(),
            before
        );
        assert_eq!(
            h.server.request(Request::McpRemove {
                name: "nope".into()
            })["ok"],
            false
        );
    }

    #[test]
    fn mcp_requests_are_refused_inside_a_pane() {
        for req in [
            Request::Mcp,
            Request::McpSet {
                name: "x".into(),
                change: Default::default(),
            },
            Request::McpRemove { name: "x".into() },
            Request::SkillSet {
                name: "x".into(),
                hidden: true,
            },
        ] {
            assert!(req.refused_in_pane(), "{req:?}");
        }
    }

    #[test]
    fn a_client_config_keeps_the_daemons_servers() {
        let mut h = Harness::new("mcp-config-set");
        set(
            &mut h,
            "keep",
            json!({"command": ["k"], "env_set": {"K_TOKEN": "v"}}),
        );
        h.attach(1);
        h.server.config_set(1, Config::default());
        assert_eq!(h.server.cfg.mcp.len(), 1);
        assert_eq!(h.server.cfg.mcp[0].env["K_TOKEN"], "v");
    }

    #[test]
    fn hidden_skills_leave_the_slash_menu_and_are_listed() {
        let mut h = Harness::new("mcp-skills");
        let config_dir = h.dir.join("claude-home");
        fs::create_dir_all(config_dir.join("skills/review")).unwrap();
        fs::write(config_dir.join("skills/review/SKILL.md"), "x").unwrap();
        fs::create_dir_all(config_dir.join("skills/no-file")).unwrap();
        // Every agent preset points into the scratch folder, never at $HOME.
        let base = config_dir.display().to_string();
        for p in h.server.cfg.presets.iter_mut() {
            p.env.insert("CLAUDE_CONFIG_DIR".into(), base.clone());
            p.env.insert("CODEX_HOME".into(), base.clone());
        }
        let status = h.server.request(Request::Mcp);
        assert_eq!(
            status["skills"],
            json!([{"name": "review", "hidden": false}])
        );
        let reply = h.server.request(Request::SkillSet {
            name: "review".into(),
            hidden: true,
        });
        assert_eq!(reply, json!({"ok": true}));
        let (saved, _) = Config::load_from(&h.server.config_file).unwrap();
        assert_eq!(saved.skills.hidden, vec!["review".to_string()]);
        let pane = h.new_agent();
        let agent = h
            .server
            .panes
            .get_mut(&pane)
            .unwrap()
            .agent
            .as_deref_mut()
            .unwrap();
        for name in ["review", "compact"] {
            agent.commands.push(SlashCommand {
                name: name.into(),
                description: String::new(),
                hint: String::new(),
            });
        }
        let commands = h.server.agent_commands(pane)["commands"].to_string();
        assert!(
            commands.contains("compact") && !commands.contains("review"),
            "{commands}"
        );
        h.server.request(Request::SkillSet {
            name: "review".into(),
            hidden: false,
        });
        let commands = h.server.agent_commands(pane)["commands"].to_string();
        assert!(commands.contains("review"), "{commands}");
    }

    #[test]
    fn a_variable_belongs_to_one_server_and_url_keys_stay_hidden() {
        let mut h = Harness::new("mcp-collide");
        let a = set(
            &mut h,
            "a",
            json!({"command": ["a"], "env_set": {"GH_TOKEN": "1"}}),
        );
        assert_eq!(a, json!({"ok": true}));
        let b = set(
            &mut h,
            "b",
            json!({"command": ["b"], "env_set": {"GH_TOKEN": "2"}}),
        );
        assert_eq!(b["ok"], false, "{b}");
        let again = set(&mut h, "a", json!({"env_set": {"GH_TOKEN": "3"}}));
        assert_eq!(again, json!({"ok": true}));
        let url = set(
            &mut h,
            "q",
            json!({"url": "https://h.test/mcp?api_key=k-secret-4"}),
        );
        assert_eq!(url, json!({"ok": true}));
        let status = h.server.request(Request::Mcp).to_string();
        assert!(!status.contains("k-secret-4"), "{status}");
        assert!(status.contains("https://h.test/mcp?…"), "{status}");
        assert!(headers_ok("http://127.0.0.1:8080/mcp") && headers_ok("https://x/y"));
        assert!(!headers_ok("http://localhost.evil.test/x"));
    }
}

//! First-run setup (#35): what is installed and signed in on this machine,
//! and the sign-in commands.
//!
//! The commands come from the daemon's own config, never from a client, and
//! run as argument lists, never through a shell. Signing in happens in an
//! ordinary terminal pane: the provider's CLI prints its page and code there
//! and keeps the token on this machine, so perch never sees it.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

use crate::config::{Config, Preset};
use crate::proto::ServerMsg;

use super::state::{IN_PANE, Server};
use super::tailscale::{self, Tailscale, run_bounded};
use super::{ClientId, ServerEvent};

const TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(5)
} else {
    Duration::from_secs(15)
};

pub(super) struct Provider {
    pub id: &'static str,
    name: &'static str,
    sign_in: &'static [&'static str],
    status: &'static [&'static str],
}

pub(super) const PROVIDERS: [Provider; 2] = [
    Provider {
        id: "claude",
        name: "Claude Code",
        sign_in: &["auth", "login"],
        status: &["auth", "status"],
    },
    Provider {
        id: "codex",
        name: "Codex",
        sign_in: &["login", "--device-auth"],
        status: &["login", "status"],
    },
];

/// The agent preset setup checks for `provider`: `<provider>-agent`, else the
/// first one of that provider. Only a configured one: nothing is guessed.
fn preset_of<'a>(cfg: &'a Config, provider: &str) -> Option<&'a Preset> {
    let ours =
        |p: &&Preset| p.agent.as_deref() == Some(provider) && !p.command.is_empty() && !p.disabled;
    cfg.presets
        .iter()
        .filter(ours)
        .find(|p| p.name == format!("{provider}-agent"))
        .or_else(|| cfg.presets.iter().find(ours))
}

/// The executable `preset` runs: an absolute path, or a name on its `PATH`.
/// A relative path would resolve against the daemon's folder, so it is none.
pub(super) fn program(preset: &Preset) -> Option<PathBuf> {
    let first = preset.command.first()?;
    let path = Path::new(first);
    if path.is_absolute() {
        return tailscale::executable(path).then(|| path.to_path_buf());
    }
    if first.contains('/') {
        return None;
    }
    let search = match preset.env.get("PATH") {
        Some(value) => value.into(),
        None => std::env::var_os("PATH")?,
    };
    std::env::split_paths(&search)
        .map(|dir| dir.join(first))
        .find(|p| p.is_absolute() && tailscale::executable(p))
}

/// The preset variables a probe or a sign-in gets: where the CLI keeps its
/// account and where it finds its programs. Not the rest (API keys and the
/// like, #76), so a probe's printed output can't carry their values back.
const PROBE_ENV: &[&str] = &["PATH", "HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME"];

fn command(preset: &Preset, program: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    command.args(&preset.command[1..]).args(args);
    command.envs(
        preset
            .env
            .iter()
            .filter(|(key, _)| PROBE_ENV.contains(&key.as_str())),
    );
    if let Some(home) = dirs::home_dir() {
        command.current_dir(home);
    }
    command
}

fn first_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(tailscale::clean(line).chars().take(80).collect())
}

/// Whether the CLI says it is signed in, and the plan when it names one. None
/// when it can't be told. Account names and addresses are never passed on.
fn signed_in(
    provider: &str,
    ok: bool,
    stdout: &str,
    stderr: &str,
) -> (Option<bool>, Option<String>) {
    if provider == "claude" {
        let Ok(status) = serde_json::from_str::<Value>(stdout) else {
            return (None, None);
        };
        let plan = status["subscriptionType"]
            .as_str()
            .filter(|p| {
                !p.is_empty() && p.len() <= 20 && p.chars().all(|c| c.is_ascii_alphanumeric())
            })
            .map(str::to_owned);
        return (status["loggedIn"].as_bool(), plan);
    }
    let said = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    if said.contains("not logged in") {
        (Some(false), None)
    } else if ok && said.contains("logged in") {
        (Some(true), None)
    } else {
        (None, None)
    }
}

pub(super) fn check(provider: &Provider, preset: Option<Preset>) -> Value {
    let mut found = json!({
        "id": provider.id,
        "name": provider.name,
        "preset": preset.as_ref().map(|p| p.name.clone()),
        "installed": false,
        "version": null,
        "signed_in": null,
        "plan": null,
        "error": null,
    });
    let Some(preset) = preset else {
        found["error"] = json!(format!("no {} agent preset in config.toml", provider.id));
        return found;
    };
    let Some(bin) = program(&preset) else {
        found["error"] = json!(format!(
            "{} not found: install it on this machine",
            tailscale::clean(&preset.command[0])
        ));
        return found;
    };
    found["installed"] = json!(true);
    let what = format!("{} --version", provider.id);
    match run_bounded(command(&preset, &bin, &["--version"]), &what, TIMEOUT) {
        Ok(out) => found["version"] = json!(first_line(&out.stdout)),
        Err(error) => found["error"] = json!(format!("{error:#}")),
    }
    let what = format!("{} {}", provider.id, provider.status.join(" "));
    match run_bounded(command(&preset, &bin, provider.status), &what, TIMEOUT) {
        Ok(out) => {
            let (yes, plan) =
                signed_in(provider.id, out.status.success(), &out.stdout, &out.stderr);
            found["signed_in"] = json!(yes);
            found["plan"] = json!(plan);
        }
        Err(error) => found["error"] = json!(format!("{error:#}")),
    }
    found
}

fn check_tailscale(configured: Option<PathBuf>) -> Value {
    let tailscale = match Tailscale::find(configured.as_deref()) {
        Ok(tailscale) => tailscale,
        Err(error) => {
            return json!({"installed": false, "version": null, "state": null,
                          "error": format!("{error:#}")});
        }
    };
    match tailscale.state() {
        Ok((version, state)) => {
            json!({"installed": true, "version": version, "state": state, "error": null})
        }
        Err(error) => json!({"installed": true, "version": null, "state": null,
                             "error": format!("{error:#}")}),
    }
}

/// Run every check; each CLI on its own thread.
fn report(presets: [Option<Preset>; 2], tailscale: Option<PathBuf>) -> Value {
    thread::scope(|scope| {
        let tailscale = scope.spawn(|| check_tailscale(tailscale));
        let providers: Vec<_> = PROVIDERS
            .iter()
            .zip(presets)
            .map(|(provider, preset)| scope.spawn(move || check(provider, preset)))
            .collect();
        let providers: Vec<Value> = providers
            .into_iter()
            .filter_map(|check| check.join().ok())
            .collect();
        json!({"ok": true, "providers": providers, "tailscale": tailscale.join().ok()})
    })
}

impl Server {
    /// Answer `setup_status` for an attached client, from a worker thread.
    pub(super) fn setup_status(&mut self, client: ClientId, id: u64) {
        let refused = if self.client_in_pane(client) {
            Some(IN_PANE)
        } else if self.setup_busy.swap(true, Ordering::SeqCst) {
            Some("a setup check is already running")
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
        let presets = PROVIDERS.map(|p| preset_of(&self.cfg, p.id).cloned());
        let tailscale = self.cfg.server.tailscale.clone();
        let events = self.events.clone();
        let busy = self.setup_busy.clone();
        thread::spawn(move || {
            let response = report(presets, tailscale);
            busy.store(false, Ordering::SeqCst);
            let _ = events.send(ServerEvent::SetupDone(client, id, response));
        });
    }

    /// config.toml as it is on disk now, so a change from setup keeps what
    /// the user edited by hand. A missing file is the running config.
    pub(super) fn read_config_file(&self) -> Result<Config> {
        if !self.config_file.exists() {
            return Ok(self.cfg.clone());
        }
        match Config::load_from(&self.config_file)? {
            (cfg, None) => Ok(cfg),
            (_, Some(warning)) => bail!(
                "{} has an error, fix it first: {warning}",
                self.config_file.display()
            ),
        }
    }

    pub(super) fn write_config_file(&self, cfg: &Config) -> Result<()> {
        let private = cfg.notify.ntfy_token.is_some();
        cfg.save_to_mode(&self.config_file, private)
            .with_context(|| format!("writing {}", self.config_file.display()))
    }

    /// `setup_defaults` (#35): make `preset` the default and, for an agent
    /// preset, set its model and permission mode. Never a mode that runs
    /// tools without asking.
    pub(super) fn setup_defaults(
        &mut self,
        preset: &str,
        model: Option<String>,
        mode: Option<String>,
    ) -> Result<()> {
        let _config = crate::config::config_write_lock();
        let mut cfg = self.read_config_file()?;
        let Some(found) = cfg.presets.iter_mut().find(|p| p.name == preset) else {
            bail!("no preset '{}' in config.toml", tailscale::clean(preset));
        };
        ensure!(!found.disabled, "{preset} is switched off in Providers");
        let agent = found.agent.clone();
        if (model.is_some() || mode.is_some()) && agent.is_none() {
            bail!("a model and a mode are for agent presets only");
        }
        if let Some(model) = &model {
            ensure!(model_token(model), "not a model name");
        }
        if let Some(mode) = &mode {
            let modes = match agent.as_deref() {
                Some(p @ ("codex" | "acp")) => super::agent::provider_modes(p),
                _ => super::agent::PERMISSION_MODES,
            };
            ensure!(
                modes.contains(&mode.as_str()),
                "permission mode must be one of {}",
                modes.join(", ")
            );
        }
        if model.is_some() {
            found.model = model;
        }
        if mode.is_some() {
            found.permission_mode = mode;
        }
        cfg.default_preset = preset.to_owned();
        self.write_config_file(&cfg)?;
        self.update_config(cfg);
        Ok(())
    }

    /// The terminal preset that signs `target` in.
    pub(super) fn sign_in_preset(&self, target: &str) -> Result<Preset, String> {
        let (command, env) = if target == "tailscale" {
            let tailscale = Tailscale::find(self.cfg.server.tailscale.as_deref())
                .map_err(|e| format!("{e:#}"))?;
            let bin = tailscale.bin().display().to_string();
            (vec![bin, "login".into()], Default::default())
        } else {
            // A provider, or one account of it by its preset's name (#76).
            let (provider, preset) = match PROVIDERS.iter().find(|p| p.id == target) {
                Some(provider) => (
                    provider,
                    preset_of(&self.cfg, provider.id)
                        .ok_or_else(|| format!("no {target} agent preset in config.toml"))?,
                ),
                None => {
                    let preset = self.account_preset(target).ok_or_else(|| {
                        "sign-in is for claude, codex, tailscale or an installed agent preset"
                            .to_string()
                    })?;
                    let provider = PROVIDERS
                        .iter()
                        .find(|p| Some(p.id) == preset.agent.as_deref())
                        .ok_or_else(|| "no sign-in for this provider".to_string())?;
                    (provider, preset)
                }
            };
            let bin = program(preset)
                .ok_or_else(|| format!("{target} is not installed on this machine"))?;
            let mut command = vec![bin.display().to_string()];
            command.extend_from_slice(&preset.command[1..]);
            command.extend(provider.sign_in.iter().map(|a| a.to_string()));
            let env = preset
                .env
                .iter()
                .filter(|(key, _)| PROBE_ENV.contains(&key.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            (command, env)
        };
        Ok(Preset {
            name: format!("{target}-sign-in"),
            command,
            env,
            ..Preset::default()
        })
    }
}

/// A model name as the CLIs take it: a short token, no spaces or flags.
pub(super) fn model_token(model: &str) -> bool {
    (1..=64).contains(&model.len())
        && !model.starts_with('-')
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::proto::{Area, Command as Cmd};
    use crate::server::agent_panes::tests::Harness;

    /// A fake CLI: logs its arguments and answers the status commands.
    fn fake(dir: &Path, name: &str, body: &str) -> String {
        let path = dir.join(name);
        let log = dir.join(format!("{name}.log"));
        fs::write(
            &path,
            format!(
                "#!/bin/sh\necho \"$* $CLAUDE_CONFIG_DIR $SECRET_KEY\" >> '{}'\n{body}\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    /// A harness whose agent presets and Tailscale are all fakes.
    fn harness(name: &str) -> Harness {
        let mut h = Harness::new(name);
        let claude = fake(
            &h.dir,
            "claude",
            r#"case "$1" in
--version) echo "9.9.9 (Claude Code)";;
auth) echo '{"loggedIn":true,"subscriptionType":"max","email":"someone@example.com"}';;
esac"#,
        );
        let tailscale = fake(
            &h.dir,
            "tailscale",
            r#"echo '{"Version":"1.2.3","BackendState":"NeedsLogin"}'"#,
        );
        for preset in &mut h.server.cfg.presets {
            match preset.agent.as_deref() {
                Some("claude") => {
                    preset.command = vec![claude.clone()];
                    preset.env.insert("CLAUDE_CONFIG_DIR".into(), "here".into());
                    preset.env.insert("SECRET_KEY".into(), "kept-out".into());
                }
                Some("codex") => preset.command = vec![h.dir.join("missing").display().to_string()],
                _ => {}
            }
        }
        h.server.cfg.server.tailscale = Some(tailscale.into());
        h
    }

    #[test]
    fn status_reports_installed_signed_in_and_tailscale_without_the_address() {
        let h = harness("setup-status");
        let presets = PROVIDERS.map(|p| preset_of(&h.server.cfg, p.id).cloned());
        let out = report(presets, h.server.cfg.server.tailscale.clone());
        let claude = &out["providers"][0];
        assert_eq!(claude["installed"], true, "{out}");
        assert_eq!(claude["version"], "9.9.9 (Claude Code)");
        assert_eq!(claude["signed_in"], true);
        assert_eq!(claude["plan"], "max");
        assert_eq!(out["providers"][1]["installed"], false);
        assert_eq!(out["tailscale"]["state"], "NeedsLogin");
        assert!(!out.to_string().contains("example.com"), "{out}");
        let log = fs::read_to_string(h.dir.join("claude.log")).unwrap();
        assert!(log.contains("auth status here"), "{log}");
        assert!(
            !log.contains("kept-out"),
            "the probe got every variable: {log}"
        );
    }

    #[test]
    fn codex_sign_in_state_is_read_from_its_words() {
        assert_eq!(
            signed_in("codex", false, "", "Not logged in").0,
            Some(false)
        );
        assert_eq!(
            signed_in("codex", true, "", "Logged in using ChatGPT").0,
            Some(true)
        );
        assert_eq!(signed_in("codex", false, "", "boom").0, None);
        assert_eq!(signed_in("claude", true, "not json", "").0, None);
    }

    #[test]
    fn sign_in_runs_the_configured_cli_with_fixed_arguments() {
        let h = harness("setup-sign-in");
        let claude = h.server.sign_in_preset("claude").unwrap();
        assert_eq!(claude.command[1..], ["auth", "login"]);
        assert!(claude.command[0].ends_with("/claude"));
        assert_eq!(claude.env["CLAUDE_CONFIG_DIR"], "here");
        assert!(claude.agent.is_none() && !claude.claude_hooks);
        let tailscale = h.server.sign_in_preset("tailscale").unwrap();
        assert_eq!(tailscale.command[1..], ["login"]);
        let missing = h.server.sign_in_preset("codex").unwrap_err();
        assert!(missing.contains("not installed"), "{missing}");
        assert!(h.server.sign_in_preset("sh -c x").is_err());
    }

    #[test]
    fn sign_in_and_status_are_refused_from_inside_a_pane() {
        let mut h = harness("setup-in-pane");
        h.attach_as(7, true);
        let area = Area {
            width: 80,
            height: 24,
        };
        let refused = h
            .server
            .command(
                7,
                Cmd::SetupSignIn {
                    target: "claude".into(),
                    area,
                },
            )
            .unwrap_err();
        assert_eq!(refused, IN_PANE);
        h.server.setup_status(7, 1);
        assert!(!h.server.setup_busy.load(Ordering::SeqCst));
        assert!(!h.dir.join("claude.log").exists());
    }

    #[test]
    fn defaults_are_written_to_config_toml_and_applied() {
        let mut h = harness("setup-defaults");
        let path = h.server.config_file.clone();
        assert!(path.starts_with(&h.dir));
        let mut on_disk = h.server.cfg.clone();
        on_disk.scrollback = 4321;
        on_disk.save_to(&path).unwrap();
        h.server
            .setup_defaults("fake-agent", Some("opus-4.5".into()), Some("plan".into()))
            .unwrap();
        let (saved, _) = Config::load_from(&path).unwrap();
        assert_eq!(saved.default_preset, "fake-agent");
        assert_eq!(saved.scrollback, 4321, "a hand edit was lost");
        let preset = saved.preset("fake-agent").unwrap();
        assert_eq!(preset.model.as_deref(), Some("opus-4.5"));
        assert_eq!(preset.permission_mode.as_deref(), Some("plan"));
        assert_eq!(h.server.cfg.default_preset, "fake-agent");
        let reply = h.server.request(crate::proto::Request::SetupDefaults {
            preset: "fake-codex".into(),
            model: None,
            mode: Some("read-only".into()),
        });
        assert_eq!(reply, json!({"ok": true, "default": "fake-codex"}));
    }

    #[test]
    fn defaults_refuse_bypass_modes_bad_models_and_unknown_presets() {
        let mut h = harness("setup-defaults-refused");
        let terminal = h
            .server
            .cfg
            .presets
            .iter()
            .find(|p| p.agent.is_none())
            .unwrap()
            .name
            .clone();
        let refused = [
            ("fake-agent", None, Some("bypassPermissions")),
            ("fake-agent", None, Some("auto")),
            ("fake-agent", None, Some("untrusted")),
            ("fake-codex", None, Some("bypass")),
            (
                "fake-codex",
                None,
                Some("dangerously-bypass-approvals-and-sandbox"),
            ),
            ("fake-codex", None, Some("acceptEdits")),
            ("fake-agent", Some("--dangerously-skip-permissions"), None),
            ("fake-agent", Some("two words"), None),
            ("fake-agent", Some(""), None),
            (terminal.as_str(), Some("opus"), None),
            ("nope", None, None),
        ];
        for (preset, model, mode) in refused {
            let result =
                h.server
                    .setup_defaults(preset, model.map(str::to_owned), mode.map(str::to_owned));
            assert!(result.is_err(), "{preset} {model:?} {mode:?}");
        }
        assert!(!h.server.config_file.exists());
        assert!(model_token("gpt-5.1-codex:high") && !model_token(&"x".repeat(65)));
        assert!(
            crate::proto::Request::SetupDefaults {
                preset: "x".into(),
                model: None,
                mode: None
            }
            .refused_in_pane()
        );
    }
}

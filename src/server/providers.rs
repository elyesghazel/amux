//! The Providers tab (#76): every agent preset is one provider account. Its
//! card shows whether the CLI is installed and signed in, and edits the
//! preset in config.toml. Environment values are write-only: only their
//! names ever go back to a client.

use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::thread;

use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};

use crate::config::Preset;
use crate::proto::{ProviderChange, ServerMsg};

use super::agent::forbidden_arg;
use super::setup::{PROVIDERS, check, model_token, program};
use super::state::{IN_PANE, Server};
use super::tailscale::clean;
use super::worktree_env::reserved_key;
use super::{ClientId, ServerEvent};

const MAX_ARGS: usize = 32;
/// Besides the forbidden flags: arguments that bring hooks, MCP servers or
/// other agents along, which profiles refuse too.
const EXTRA_FLAGS: &[&str] = &["--plugin-dir", "--plugin-url", "--agents", "--agent"];
const MAX_MODELS: usize = 32;
const MAX_ENV_VALUE: usize = 8 * 1024;

/// The variable that gives each provider's CLI its own config folder, so a
/// second account signs in apart from the first.
fn account_var(provider: &str) -> Option<&'static str> {
    match provider {
        "claude" => Some("CLAUDE_CONFIG_DIR"),
        "codex" => Some("CODEX_HOME"),
        _ => None,
    }
}

/// A preset or account name: lowercase letters, digits and `-`.
fn name_ok(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// A variable a provider account may set: a well-formed name, and none that
/// picks which code runs (`PATH`, `LD_*`, `NODE_OPTIONS`, ...), perch's own,
/// or the account folders, which only "add another account" sets.
fn env_name_ok(name: &str) -> bool {
    let provider = ["ANTHROPIC_", "OPENAI_", "CLAUDE_", "CODEX_"]
        .iter()
        .any(|prefix| name.starts_with(prefix));
    let mut bytes = name.bytes();
    (provider || !reserved_key(name))
        && !matches!(name, "CLAUDE_CONFIG_DIR" | "CODEX_HOME")
        && !name.starts_with("PERCH_")
        && !name.starts_with("AMUX_")
        && (1..=64).contains(&name.len())
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// What a card shows about `preset`, without the probe and without any
/// environment value.
fn card(preset: &Preset, default: &str) -> Value {
    let provider = preset.agent.clone().unwrap_or_default();
    let account = account_var(&provider).is_some_and(|var| preset.env.contains_key(var));
    json!({
        "preset": preset.name,
        "provider": provider,
        "enabled": !preset.disabled,
        "default": preset.name == default,
        "program": preset.command.first(),
        "args": preset.command.get(1..).unwrap_or_default(),
        "env": preset.env.keys().collect::<Vec<_>>(),
        "model": preset.model,
        "models": preset.models,
        "permission_mode": preset.permission_mode,
        "own_account": account,
    })
}

/// Every card, each CLI probed on its own thread.
fn report(presets: Vec<Preset>, default: String) -> Value {
    thread::scope(|scope| {
        let cards: Vec<_> = presets
            .into_iter()
            .map(|preset| {
                let default = &default;
                scope.spawn(move || {
                    let mut out = card(&preset, default);
                    let provider = PROVIDERS
                        .iter()
                        .find(|p| Some(p.id) == preset.agent.as_deref());
                    let probe = match provider {
                        Some(provider) => check(provider, Some(preset)),
                        None => json!({"installed": null, "error": "no probe for this provider"}),
                    };
                    for key in ["name", "installed", "version", "signed_in", "plan", "error"] {
                        out[key] = probe.get(key).cloned().unwrap_or(Value::Null);
                    }
                    out
                })
            })
            .collect();
        let cards: Vec<Value> = cards.into_iter().filter_map(|c| c.join().ok()).collect();
        json!({"ok": true, "providers": cards})
    })
}

impl Server {
    /// Answer `providers` for an attached client, from a worker thread.
    pub(super) fn providers_status(&mut self, client: ClientId, id: u64) {
        let refused = if self.client_in_pane(client) {
            Some(IN_PANE)
        } else if self.setup_busy.swap(true, Ordering::SeqCst) {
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
        let presets: Vec<Preset> = self
            .cfg
            .presets
            .iter()
            .filter(|p| p.agent.is_some())
            .cloned()
            .collect();
        let default = self.cfg.default_preset.clone();
        let events = self.events.clone();
        let busy = self.setup_busy.clone();
        thread::spawn(move || {
            let response = report(presets, default);
            busy.store(false, Ordering::SeqCst);
            let _ = events.send(ServerEvent::SetupDone(client, id, response));
        });
    }

    /// `provider_set` (#76): change one agent preset in config.toml.
    pub(super) fn provider_set(&mut self, name: &str, change: ProviderChange) -> Result<()> {
        let _config = crate::config::config_write_lock();
        let mut cfg = self.read_config_file()?;
        let Some(preset) = cfg
            .presets
            .iter_mut()
            .find(|p| p.name == name && p.agent.is_some())
        else {
            bail!("no agent preset '{}' in config.toml", clean(name));
        };
        if let Some(enabled) = change.enabled {
            preset.disabled = !enabled;
        }
        if let Some(path) = change.program {
            let ok = !path.is_empty()
                && path.len() <= 4096
                && !path.starts_with('-')
                && !path.contains('\0')
                && (Path::new(&path).is_absolute() || !path.contains('/'));
            ensure!(ok, "the program is an absolute path or a name on PATH");
            if preset.command.is_empty() {
                preset.command.push(path);
            } else {
                preset.command[0] = path;
            }
        }
        if let Some(args) = change.args {
            ensure!(args.len() <= MAX_ARGS, "at most {MAX_ARGS} arguments");
            ensure!(
                args.is_empty() || preset.agent.as_deref() != Some("codex"),
                "perch starts codex as `<program> app-server`: no extra arguments"
            );
            for arg in &args {
                ensure!(
                    arg.len() <= 1024 && !arg.contains('\0'),
                    "an argument is too long"
                );
                let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
                ensure!(
                    !EXTRA_FLAGS.contains(&flag),
                    "'{}' is not allowed: it loads plugins or agents perch didn't choose",
                    clean(arg)
                );
                ensure!(
                    !forbidden_arg(arg),
                    "'{}' is not allowed: perch sets permissions itself",
                    clean(arg)
                );
            }
            ensure!(
                !preset.command.is_empty(),
                "set the program before its arguments"
            );
            preset.command.truncate(1);
            preset.command.extend(args);
        }
        if let Some(model) = change.model {
            if model.is_empty() {
                preset.model = None;
            } else {
                ensure!(model_token(&model), "not a model name");
                preset.model = Some(model);
            }
        }
        if let Some(mut models) = change.models {
            models.retain(|m| !m.is_empty());
            models.dedup();
            ensure!(models.len() <= MAX_MODELS, "at most {MAX_MODELS} models");
            ensure!(models.iter().all(|m| model_token(m)), "not a model name");
            preset.models = models;
        }
        for key in &change.env_remove {
            preset.env.remove(key);
        }
        for (key, value) in change.env_set {
            ensure!(
                env_name_ok(&key),
                "'{}' is not a variable name",
                clean(&key)
            );
            ensure!(
                value.len() <= MAX_ENV_VALUE && !value.contains('\0'),
                "the value of {key} is too long"
            );
            preset.env.insert(key, value);
        }
        if preset.disabled && cfg.default_preset == name {
            bail!("the default preset can't be switched off: pick another default first");
        }
        let private = cfg.presets.iter().any(|p| !p.env.is_empty());
        let private = private || cfg.notify.ntfy_token.is_some();
        cfg.save_to_mode(&self.config_file, private)?;
        self.update_config(cfg);
        Ok(())
    }

    /// `provider_account_add` (#76): `<from>-<name>`, a copy of agent preset
    /// `from` whose CLI keeps its sign-in in its own folder next to
    /// config.toml. Returns the new preset's name.
    pub(super) fn provider_account_add(&mut self, from: &str, name: &str) -> Result<String> {
        ensure!(
            name_ok(name),
            "an account name is lowercase letters, digits and -"
        );
        let _config = crate::config::config_write_lock();
        let mut cfg = self.read_config_file()?;
        let Some(source) = cfg
            .presets
            .iter()
            .find(|p| p.name == from && p.agent.is_some())
        else {
            bail!("no agent preset '{}' in config.toml", clean(from));
        };
        let provider = source.agent.clone().unwrap_or_default();
        let Some(var) = account_var(&provider) else {
            bail!("{} has no separate accounts", clean(&provider));
        };
        let new_name = format!("{provider}-{name}");
        ensure!(
            cfg.presets.iter().all(|p| p.name != new_name),
            "there is already a preset '{new_name}'"
        );
        let folder = self.config_file.with_file_name("accounts").join(&new_name);
        ensure!(
            !folder.exists(),
            "{} already exists: remove it first, it may hold an old sign-in",
            folder.display()
        );
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&folder)?;
        let mut preset = source.clone();
        preset.name = new_name.clone();
        preset.disabled = false;
        // A separate account: none of the source's keys or tokens.
        preset
            .env
            .retain(|key, _| !key.starts_with("ANTHROPIC_") && !key.starts_with("OPENAI_"));
        preset.env.insert(var.into(), folder.display().to_string());
        cfg.presets.push(preset);
        cfg.save_to_mode(&self.config_file, true)?;
        self.update_config(cfg);
        Ok(new_name)
    }

    /// Whether `target` names an agent preset that can sign in on its own.
    pub(super) fn account_preset(&self, target: &str) -> Option<&Preset> {
        self.cfg
            .presets
            .iter()
            .find(|p| {
                p.name == target
                    && !p.disabled
                    && PROVIDERS.iter().any(|v| Some(v.id) == p.agent.as_deref())
            })
            .filter(|p| program(p).is_some())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::config::Config;
    use crate::proto::{AgentState, Request};
    use crate::server::agent_panes::tests::Harness;

    fn argv_lines(h: &Harness) -> Vec<String> {
        fs::read_to_string(h.dir.join("fake.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("{\"argv\""))
            .map(String::from)
            .collect()
    }

    fn set(h: &mut Harness, preset: &str, change: Value) -> Value {
        let mut req = json!({"op": "provider_set", "preset": preset});
        req.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        h.server.request(serde_json::from_value(req).unwrap())
    }

    #[test]
    fn a_changed_default_model_reaches_the_next_agent_and_config_toml() {
        let mut h = Harness::new("providers-model");
        let reply = set(&mut h, "fake-agent", json!({"model": "opus-test-1"}));
        assert_eq!(reply, json!({"ok": true}));
        let (saved, _) = Config::load_from(&h.server.config_file).unwrap();
        assert_eq!(
            saved.preset("fake-agent").unwrap().model.as_deref(),
            Some("opus-test-1")
        );
        let pane = h.new_agent();
        h.server.agent_prompt(pane, "hi").unwrap();
        h.pump("reply", |s| s.panes[&pane].state == AgentState::Done);
        let argv = argv_lines(&h);
        assert!(argv[0].contains(r#""--model", "opus-test-1""#), "{argv:?}");
    }

    #[test]
    fn env_values_are_write_only_and_config_goes_private() {
        let mut h = Harness::new("providers-env");
        let reply = set(
            &mut h,
            "fake-agent",
            json!({"env_set": {"ANTHROPIC_API_KEY": "sk-secret-value"}}),
        );
        assert_eq!(reply, json!({"ok": true}));
        let path = h.server.config_file.clone();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let cards = report(
            h.server
                .cfg
                .presets
                .iter()
                .filter(|p| p.agent.is_some())
                .cloned()
                .collect(),
            h.server.cfg.default_preset.clone(),
        );
        let text = cards.to_string();
        assert!(text.contains("ANTHROPIC_API_KEY"), "{text}");
        assert!(!text.contains("sk-secret-value"), "{text}");
        assert!(!text.contains("fake.log"), "env values leak: {text}");
        let presets = h.server.request(Request::Presets).to_string();
        assert!(!presets.contains("sk-secret-value"), "{presets}");
        let removed = set(
            &mut h,
            "fake-agent",
            json!({"env_remove": ["ANTHROPIC_API_KEY"]}),
        );
        assert_eq!(removed, json!({"ok": true}));
        assert!(
            !h.server
                .cfg
                .preset("fake-agent")
                .unwrap()
                .env
                .contains_key("ANTHROPIC_API_KEY")
        );
    }

    #[test]
    fn a_missing_cli_reads_not_installed() {
        let mut h = Harness::new("providers-missing");
        let missing = h.dir.join("no-such-cli").display().to_string();
        assert_eq!(
            set(&mut h, "fake-codex", json!({"program": missing})),
            json!({"ok": true})
        );
        let cards = report(
            vec![h.server.cfg.preset("fake-codex").unwrap().clone()],
            String::new(),
        );
        let codex = &cards["providers"][0];
        assert_eq!(codex["installed"], false, "{cards}");
        assert!(
            codex["error"].as_str().unwrap().contains("not found"),
            "{cards}"
        );
    }

    #[test]
    fn bad_changes_are_refused_and_nothing_is_written() {
        let mut h = Harness::new("providers-refused");
        let refused = [
            json!({"args": ["--dangerously-skip-permissions"]}),
            json!({"args": ["--permission-mode=bypassPermissions"]}),
            json!({"args": ["--settings", "/tmp/x.json"]}),
            json!({"model": "--evil"}),
            json!({"models": ["two words"]}),
            json!({"program": "relative/claude"}),
            json!({"program": "-c"}),
            json!({"env_set": {"lower": "x"}}),
            json!({"env_set": {"A=B": "x"}}),
            json!({"env_set": {"LD_PRELOAD": "/tmp/x.so"}}),
            json!({"env_set": {"NODE_OPTIONS": "--require /tmp/x.js"}}),
            json!({"env_set": {"PATH": "/tmp"}}),
            json!({"env_set": {"CLAUDE_CONFIG_DIR": "/tmp/work"}}),
            json!({"env_set": {"PERCH_SOCKET": "/tmp/s"}}),
            json!({"args": ["--plugin-dir", "/tmp/p"]}),
            json!({"args": ["--agents={}"]}),
        ];
        for change in refused {
            let reply = set(&mut h, "fake-agent", change.clone());
            assert_eq!(reply["ok"], false, "{change} {reply}");
        }
        assert!(set(&mut h, "shell", json!({"model": "x"}))["ok"] == false);
        let codex = set(&mut h, "fake-codex", json!({"args": ["--foo"]}));
        assert_eq!(codex["ok"], false, "{codex}");
        assert!(!h.server.config_file.exists());
    }

    #[test]
    fn a_disabled_preset_starts_nothing_and_the_default_stays_on() {
        let mut h = Harness::new("providers-disabled");
        assert_eq!(
            set(&mut h, "fake-codex", json!({"enabled": false})),
            json!({"ok": true})
        );
        assert!(h.server.cfg.preset("fake-codex").is_none());
        let spawned = h.server.request(
            serde_json::from_value(json!({
                "op": "spawn", "preset": "fake-codex", "cwd": h.dir
            }))
            .unwrap(),
        );
        assert_eq!(spawned["ok"], false, "{spawned}");
        h.server.cfg.default_preset = "fake-agent".into();
        h.server.cfg.save_to(&h.server.config_file).unwrap();
        let reply = set(&mut h, "fake-agent", json!({"enabled": false}));
        assert_eq!(reply["ok"], false, "{reply}");
    }

    #[test]
    fn a_second_account_gets_its_own_folder_and_can_be_picked() {
        let mut h = Harness::new("providers-account");
        let reply = h.server.request(Request::ProviderAccountAdd {
            from: "fake-agent".into(),
            name: "work".into(),
        });
        assert_eq!(reply, json!({"ok": true, "preset": "claude-work"}));
        let preset = h.server.cfg.preset("claude-work").unwrap().clone();
        let folder = Path::new(&preset.env["CLAUDE_CONFIG_DIR"]).to_path_buf();
        assert!(folder.starts_with(&h.dir), "{folder:?}");
        let mode = fs::metadata(&folder).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        let again = h.server.request(Request::ProviderAccountAdd {
            from: "fake-agent".into(),
            name: "work".into(),
        });
        assert_eq!(again["ok"], false);
        for bad in ["../x", "Work", "", "a b"] {
            let reply = h.server.request(Request::ProviderAccountAdd {
                from: "fake-agent".into(),
                name: bad.into(),
            });
            assert_eq!(reply["ok"], false, "{bad}");
        }
        // Picking it when starting an agent: the CLI sees the account folder.
        let pane = h.new_agent_of(None, "claude-work", None);
        h.server.agent_prompt(pane, "hi").unwrap();
        h.pump("reply", |s| s.panes[&pane].state == AgentState::Done);
        assert_eq!(
            h.server.panes[&pane]
                .agent
                .as_ref()
                .unwrap()
                .spec
                .env
                .iter()
                .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
                .map(|(_, v)| v.clone()),
            Some(folder.display().to_string())
        );
        // It signs in on its own.
        let sign_in = h.server.sign_in_preset("claude-work").unwrap();
        assert_eq!(
            sign_in.env["CLAUDE_CONFIG_DIR"],
            folder.display().to_string()
        );
        assert_eq!(sign_in.command[1..], ["auth", "login"]);
        assert!(h.server.sign_in_preset("shell").is_err());
    }

    #[test]
    fn providers_are_refused_inside_a_pane() {
        let mut h = Harness::new("providers-in-pane");
        h.attach_as(7, true);
        h.server.providers_status(7, 1);
        assert!(!h.server.setup_busy.load(Ordering::SeqCst));
        for req in [
            Request::Providers,
            Request::ProviderSet {
                preset: "fake-agent".into(),
                change: ProviderChange::default(),
            },
            Request::ProviderAccountAdd {
                from: "fake-agent".into(),
                name: "x".into(),
            },
        ] {
            assert!(req.refused_in_pane(), "{req:?}");
        }
    }

    #[test]
    fn with_every_preset_of_a_provider_off_none_starts_without_a_name() {
        let mut h = Harness::new("providers-all-off");
        assert_eq!(
            set(&mut h, "fake-agent", json!({"enabled": false})),
            json!({"ok": true})
        );
        let refused = h
            .server
            .resolve_agent(None, None, Some(h.dir.clone()), None);
        let error = refused.map(|(name, _)| name).unwrap_err();
        assert!(error.contains("switched off"), "{error}");
        assert!(h.server.sign_in_preset("fake-agent").is_err());
        let listed = h.server.request(Request::Presets).to_string();
        assert!(!listed.contains("fake-agent"), "{listed}");
        assert!(h.server.setup_defaults("fake-agent", None, None).is_err());
    }

    #[test]
    fn a_client_config_keeps_the_daemons_presets() {
        let mut h = Harness::new("providers-config-set");
        let stale = h.server.cfg.clone();
        set(
            &mut h,
            "fake-agent",
            json!({"env_set": {"ANTHROPIC_API_KEY": "k"}}),
        );
        set(&mut h, "fake-codex", json!({"enabled": false}));
        let mut from_tui = stale;
        from_tui.scrollback = 777;
        h.server.config_set(0, from_tui);
        assert_eq!(h.server.cfg.scrollback, 777);
        assert!(
            h.server
                .cfg
                .presets
                .iter()
                .any(|p| p.name == "fake-codex" && p.disabled)
        );
        assert!(
            h.server
                .cfg
                .preset("fake-agent")
                .unwrap()
                .env
                .contains_key("ANTHROPIC_API_KEY")
        );
    }

    #[test]
    fn a_new_account_takes_no_keys_and_no_old_folder() {
        let mut h = Harness::new("providers-account-clean");
        set(
            &mut h,
            "fake-agent",
            json!({"env_set": {"ANTHROPIC_API_KEY": "k"}}),
        );
        let add = |h: &mut Harness| {
            h.server.request(Request::ProviderAccountAdd {
                from: "fake-agent".into(),
                name: "two".into(),
            })
        };
        assert_eq!(add(&mut h)["ok"], true);
        let env = &h.server.cfg.preset("claude-two").unwrap().env;
        assert!(!env.contains_key("ANTHROPIC_API_KEY"), "{env:?}");
        // Gone from config.toml, its folder left behind: not reused.
        let mut cfg = h.server.cfg.clone();
        cfg.presets.retain(|p| p.name != "claude-two");
        cfg.save_to(&h.server.config_file).unwrap();
        h.server.update_config(cfg);
        let again = add(&mut h);
        assert!(
            again["error"].as_str().unwrap().contains("already exists"),
            "{again}"
        );
    }
}

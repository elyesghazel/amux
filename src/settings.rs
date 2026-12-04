//! The settings overlay edits Config through its TOML form, so every item is
//! just a dotted key and the value type comes from the config itself.

use crate::config::Config;

pub enum Kind {
    Bool,
    Choice(&'static [&'static str]),
    Num {
        min: i64,
        max: i64,
        step: i64,
    },
    Text,
    /// One of the configured preset names.
    Preset,
}

pub struct Item {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub help: &'static str,
}

pub const SECTIONS: &[(&str, &[Item])] = &[
    (
        "General",
        &[
            Item {
                key: "prefix",
                label: "Prefix key",
                kind: Kind::Text,
                help: "Press it, then a command key. e.g. ctrl+b, ctrl+a, ctrl+space",
            },
            Item {
                key: "default_preset",
                label: "Default preset",
                kind: Kind::Preset,
                help: "What new workspaces and splits start",
            },
            Item {
                key: "inherit_cwd",
                label: "Splits inherit cwd",
                kind: Kind::Bool,
                help: "New panes start in the focused pane's directory",
            },
            Item {
                key: "mouse",
                label: "Mouse",
                kind: Kind::Bool,
                help: "Click to focus, wheel to scroll. Hold shift to select text in most terminals",
            },
            Item {
                key: "keyboard_enhancement",
                label: "Kitty keyboard protocol",
                kind: Kind::Bool,
                help: "Lets shift+enter reach agents. Applies on next start",
            },
            Item {
                key: "close_on_clean_exit",
                label: "Close pane on exit 0",
                kind: Kind::Bool,
                help: "Failed processes stay open so you can read the error",
            },
            Item {
                key: "show_keys",
                label: "Show pressed keys",
                kind: Kind::Bool,
                help: "Caption each hotkey at the bottom, for recording demos",
            },
            Item {
                key: "confirm_close",
                label: "Confirm close/quit",
                kind: Kind::Bool,
                help: "Ask before killing a running pane",
            },
            Item {
                key: "scrollback",
                label: "Scrollback lines",
                kind: Kind::Num {
                    min: 0,
                    max: 200_000,
                    step: 1000,
                },
                help: "Per pane, for new panes",
            },
        ],
    ),
    (
        "Rings",
        &[
            Item {
                key: "rings.pulse",
                label: "Pulse",
                kind: Kind::Bool,
                help: "Animate the attention ring",
            },
            Item {
                key: "rings.clear_on_focus",
                label: "Clear on focus",
                kind: Kind::Bool,
                help: "Off: ring stays until you type into the pane",
            },
            Item {
                key: "rings.on_bell",
                label: "Ring on bell",
                kind: Kind::Bool,
                help: "Terminal bell (BEL) rings the pane",
            },
            Item {
                key: "rings.on_osc",
                label: "Ring on OSC notify",
                kind: Kind::Bool,
                help: "OSC 9 / 99 / 777 notifications from the app",
            },
            Item {
                key: "rings.on_idle",
                label: "Ring when agent idles",
                kind: Kind::Bool,
                help: "For agents without hooks: quiet after your prompt = your turn",
            },
            Item {
                key: "rings.idle_secs",
                label: "Idle after (s)",
                kind: Kind::Num {
                    min: 1,
                    max: 300,
                    step: 1,
                },
                help: "Seconds of silence before an agent counts as idle",
            },
        ],
    ),
    (
        "Notifications",
        &[
            Item {
                key: "notify.terminal",
                label: "Outer terminal",
                kind: Kind::Choice(&["osc9", "osc777", "osc99", "bell", "none"]),
                help: "Desktop notification via your terminal, works over ssh. osc9: Ghostty/iTerm/WezTerm, osc99: kitty",
            },
            Item {
                key: "notify.only_unfocused",
                label: "Only when not looking",
                kind: Kind::Bool,
                help: "Skip if the ringing pane is focused and the terminal has focus",
            },
            Item {
                key: "notify.command",
                label: "Command",
                kind: Kind::Text,
                help: "Run on every ring, gets $PERCH_TITLE $PERCH_MESSAGE. e.g. notify-send \"$PERCH_TITLE\" \"$PERCH_MESSAGE\"",
            },
        ],
    ),
    (
        "Agents",
        &[
            Item {
                key: "agents.enabled",
                label: "Agent tools",
                kind: Kind::Bool,
                help: "Claude panes get perch tools to spawn and steer visible sub-agents. New panes only",
            },
            Item {
                key: "agents.preset",
                label: "Spawned preset",
                kind: Kind::Preset,
                help: "What a spawned agent runs when the caller names no preset",
            },
            Item {
                key: "agents.max_agents",
                label: "Max agents",
                kind: Kind::Num {
                    min: 1,
                    max: 64,
                    step: 1,
                },
                help: "Spawned agents alive at once",
            },
            Item {
                key: "agents.max_per_workspace",
                label: "Panes per workspace",
                kind: Kind::Num {
                    min: 2,
                    max: 16,
                    step: 1,
                },
                help: "More agents go to an overflow workspace",
            },
            Item {
                key: "agents.max_depth",
                label: "Max nesting",
                kind: Kind::Num {
                    min: 1,
                    max: 5,
                    step: 1,
                },
                help: "1: only your agents spawn. 2: their agents may spawn too",
            },
            Item {
                key: "agents.control_any",
                label: "Control any pane",
                kind: Kind::Bool,
                help: "Off: agents only read/type into panes they spawned",
            },
            Item {
                key: "agents.ask_before_spawn",
                label: "Ask before spawn",
                kind: Kind::Bool,
                help: "Claude asks you before spawn/send/close tool calls. New panes only",
            },
        ],
    ),
    (
        "Sidebar",
        &[
            Item {
                key: "sidebar.visible",
                label: "Visible",
                kind: Kind::Bool,
                help: "Vertical workspace tabs",
            },
            Item {
                key: "sidebar.width",
                label: "Width",
                kind: Kind::Num {
                    min: 16,
                    max: 60,
                    step: 2,
                },
                help: "Columns",
            },
            Item {
                key: "sidebar.position",
                label: "Position",
                kind: Kind::Choice(&["left", "right"]),
                help: "",
            },
            Item {
                key: "sidebar.show_cwd",
                label: "Show directory",
                kind: Kind::Bool,
                help: "",
            },
            Item {
                key: "sidebar.show_branch",
                label: "Show git branch",
                kind: Kind::Bool,
                help: "",
            },
            Item {
                key: "sidebar.show_message",
                label: "Show last message",
                kind: Kind::Bool,
                help: "Latest notification text under each workspace",
            },
        ],
    ),
    (
        "Theme",
        &[
            Item {
                key: "theme.variant",
                label: "Colours",
                kind: Kind::Choice(&["dark", "light"]),
                help: "the web client's dark or light tokens",
            },
            Item {
                key: "theme.accent",
                label: "Accent",
                kind: Kind::Text,
                help: "#rrggbb, a color name or 0-255; empty = theme",
            },
            Item {
                key: "theme.attention",
                label: "Attention ring",
                kind: Kind::Text,
                help: "",
            },
            Item {
                key: "theme.done",
                label: "Done ring",
                kind: Kind::Text,
                help: "",
            },
            Item {
                key: "theme.working",
                label: "Working",
                kind: Kind::Text,
                help: "",
            },
            Item {
                key: "theme.error",
                label: "Error",
                kind: Kind::Text,
                help: "",
            },
            Item {
                key: "theme.muted",
                label: "Muted text",
                kind: Kind::Text,
                help: "",
            },
            Item {
                key: "theme.border",
                label: "Pane border",
                kind: Kind::Text,
                help: "",
            },
            Item {
                key: "theme.sidebar_bg",
                label: "Sidebar background",
                kind: Kind::Text,
                help: "empty = theme, reset = terminal background",
            },
            Item {
                key: "theme.status_bg",
                label: "Status bar background",
                kind: Kind::Text,
                help: "",
            },
            Item {
                key: "theme.border_style",
                label: "Border style",
                kind: Kind::Choice(&["rounded", "plain", "thick", "double"]),
                help: "",
            },
        ],
    ),
];

pub fn flat() -> Vec<(&'static str, &'static Item)> {
    SECTIONS
        .iter()
        .flat_map(|(s, items)| items.iter().map(move |i| (*s, i)))
        .collect()
}

fn lookup<'a>(v: &'a mut toml::Value, key: &str) -> Option<&'a mut toml::Value> {
    let mut cur = v;
    for part in key.split('.') {
        cur = cur.as_table_mut()?.get_mut(part)?;
    }
    Some(cur)
}

pub fn get(cfg: &Config, key: &str) -> String {
    let mut v = toml::Value::try_from(cfg).unwrap();
    match lookup(&mut v, key) {
        Some(toml::Value::String(s)) => s.clone(),
        Some(toml::Value::Boolean(b)) => {
            if *b {
                "on".into()
            } else {
                "off".into()
            }
        }
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

pub fn set(cfg: &mut Config, key: &str, raw: &str) -> Result<(), String> {
    let mut v = toml::Value::try_from(&*cfg).map_err(|e| e.to_string())?;
    let slot = lookup(&mut v, key).ok_or("unknown setting")?;
    *slot = match slot {
        toml::Value::Boolean(_) => toml::Value::Boolean(matches!(raw, "on" | "true" | "yes" | "1")),
        toml::Value::Integer(_) => {
            toml::Value::Integer(raw.trim().parse().map_err(|_| "not a number")?)
        }
        _ => toml::Value::String(raw.to_string()),
    };
    *cfg = v.try_into().map_err(|e: toml::de::Error| e.to_string())?;
    Ok(())
}

/// left/right on an item: flip a bool, cycle a choice, step a number.
pub fn step(cfg: &mut Config, item: &Item, dir: i64) -> Result<(), String> {
    let cur = get(cfg, item.key);
    let next = match &item.kind {
        Kind::Bool => {
            if cur == "on" {
                "off".to_string()
            } else {
                "on".to_string()
            }
        }
        Kind::Choice(opts) => cycle(opts.iter().map(|s| s.to_string()).collect(), &cur, dir),
        Kind::Preset => cycle(
            cfg.presets.iter().map(|p| p.name.clone()).collect(),
            &cur,
            dir,
        ),
        Kind::Num { min, max, step } => {
            let n: i64 = cur.parse().unwrap_or(*min);
            (n + dir * step).clamp(*min, *max).to_string()
        }
        Kind::Text => return Ok(()),
    };
    set(cfg, item.key, &next)
}

fn cycle(opts: Vec<String>, cur: &str, dir: i64) -> String {
    if opts.is_empty() {
        return cur.to_string();
    }
    let i = opts.iter().position(|o| o == cur).unwrap_or(0) as i64;
    let n = opts.len() as i64;
    opts[((i + dir).rem_euclid(n)) as usize].clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut c = Config::default();
        set(&mut c, "rings.idle_secs", "12").unwrap();
        assert_eq!(c.rings.idle_secs, 12);
        set(&mut c, "sidebar.visible", "off").unwrap();
        assert!(!c.sidebar.visible);
        set(&mut c, "theme.accent", "#ff0000").unwrap();
        assert_eq!(get(&c, "theme.accent"), "#ff0000");
        let item = flat()
            .into_iter()
            .find(|(_, i)| i.key == "notify.terminal")
            .unwrap()
            .1;
        step(&mut c, item, 1).unwrap();
        assert_eq!(c.notify.terminal, "osc777");
        for (_, i) in flat() {
            assert!(
                !get(&c, i.key).is_empty() || matches!(i.kind, Kind::Text),
                "{}",
                i.key
            );
        }
    }
}

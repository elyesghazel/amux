//! The slash commands an agent offers (#82): built-in ones like `/compact`,
//! the user's and the project's commands, and skills.
//!
//! Claude Code lists them with a description in its answer to `initialize`
//! (`commands: [{name, description, argumentHint}]`) and by name only in the
//! `system`/`init` message (`slash_commands`). A project's commands come from
//! a folder the agent can write, so every field is untrusted: names are kept
//! only when plain, texts are clipped and stripped of control characters.

use serde::Serialize;
use serde_json::Value;

use super::visible;

/// Most commands kept per agent.
pub const MAX_COMMANDS: usize = 300;
const MAX_NAME: usize = 64;
const MAX_DESCRIPTION: usize = 200;
const MAX_HINT: usize = 80;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlashCommand {
    /// Without the leading `/`.
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// What it takes after the name, e.g. `<instructions>`.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub hint: String,
}

/// A command name that can be typed after `/`: letters, digits and `:_.-`
/// (plugin commands are `plugin:name`), not starting with a separator.
fn name_of(value: &Value) -> Option<String> {
    let name = value.as_str()?.trim();
    let name = name.strip_prefix('/').unwrap_or(name);
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '_' | '.' | '-'));
    ok.then(|| name.to_owned())
}

fn text(value: &Value, max: usize) -> String {
    // Clipped before marking, so a marker is never cut in half.
    let raw: String = value.as_str().unwrap_or("").chars().take(max).collect();
    visible(raw.replace(['\n', '\r', '\t'], " ").trim())
}

fn push(list: &mut Vec<SlashCommand>, command: SlashCommand) {
    if let Some(known) = list.iter_mut().find(|c| c.name == command.name) {
        // The described entry wins over a bare name.
        if known.description.is_empty() {
            known.description = command.description;
        }
        if known.hint.is_empty() {
            known.hint = command.hint;
        }
    } else if list.len() < MAX_COMMANDS {
        list.push(command);
    }
}

/// Add the `commands` of Claude's `initialize` answer.
pub fn add_described(list: &mut Vec<SlashCommand>, commands: &Value) {
    for entry in commands.as_array().into_iter().flatten() {
        let Some(name) = name_of(&entry["name"]) else {
            continue;
        };
        push(
            list,
            SlashCommand {
                name,
                description: text(&entry["description"], MAX_DESCRIPTION),
                hint: text(&entry["argumentHint"], MAX_HINT),
            },
        );
    }
}

/// Add the names of the `system`/`init` message's `slash_commands`.
pub fn add_names(list: &mut Vec<SlashCommand>, names: &Value) {
    for name in names.as_array().into_iter().flatten().filter_map(name_of) {
        push(
            list,
            SlashCommand {
                name,
                description: String::new(),
                hint: String::new(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn described_commands_are_kept_plain_and_merged_with_names() {
        let mut list = Vec::new();
        add_names(
            &mut list,
            &json!(["compact", "/review", "../x", "a b", "-rf", 7]),
        );
        add_described(
            &mut list,
            &json!([
                {"name": "compact", "description": "Clear history\u{1b}[31m but keep\na summary", "argumentHint": "<instructions>"},
                {"name": "plugin:deploy", "description": "Ship it"},
                {"name": "x".repeat(65), "description": "too long"},
                {"description": "no name"},
            ]),
        );
        let names: Vec<_> = list.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["compact", "review", "plugin:deploy"]);
        assert_eq!(list[0].hint, "<instructions>");
        assert!(!list[0].description.contains('\u{1b}'));
        assert!(!list[0].description.contains('\n'));
        assert!(list[0].description.starts_with("Clear history"));
        assert_eq!(list[1].description, "");
    }

    #[test]
    fn the_list_is_bounded() {
        let mut list = Vec::new();
        let many: Vec<_> = (0..MAX_COMMANDS + 50).map(|i| format!("c{i}")).collect();
        add_names(&mut list, &json!(many));
        assert_eq!(list.len(), MAX_COMMANDS);
        let long = "d".repeat(5000);
        add_described(&mut list, &json!([{"name": "c0", "description": long}]));
        assert_eq!(list[0].description.chars().count(), MAX_DESCRIPTION);
        assert!(list[0].description.starts_with("ddd"));
    }
}

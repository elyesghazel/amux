# amux

A terminal multiplexer for coding agents. Runs anywhere a terminal runs, also over ssh.

Vertical workspace tabs, split panes, and notification rings: when an agent in a pane needs you or finishes, the pane border lights up, the sidebar shows what it said, and your terminal can raise a desktop notification.

```
 amux  ● 2              │┏ ● claude ━━━━━━━━━━━━━━━━━━━━━━━━━ ~/src/api  main ┓
                        │┃ ...                                                ┃
▌ 1 ● api               │┃                                                    ┃
▌     claude ·  main    │┗ Claude needs your permission to use Bash ━━━━━━━━━┛
▌     Claude needs your…│
                        │
  2 ⠹ web               │
      codex ·  feat/ui  │
```

## Install

```sh
cargo install --path .
```

Linux, any terminal. Truecolor recommended.

## Use

```sh
amux            # start with the default preset (your shell)
amux claude     # first workspace runs the claude preset
amux -- htop    # first workspace runs any command
```

The prefix is `ctrl+b`, then:

| key | |
|---|---|
| `a` | launcher: pick a preset (shell, claude, codex, ...) as a workspace or split |
| `c` | new workspace |
| `\|` `-` | split right / down |
| arrows, `hjkl` | move focus (also `alt+arrows` without prefix) |
| `HJKL` | resize |
| `z` | zoom pane |
| `x` | close pane |
| `1`-`9`, `n`, `p` | switch workspace (also `alt+1..9`) |
| `u` | jump to the latest ring (also `alt+u`) |
| `i` | ring inbox |
| `r` | rename workspace |
| `[` | scroll back (wheel works too) |
| `s` | settings |
| `?` | help |
| `q` | quit |

Press the prefix twice to send it to the program in the pane.

## Rings

A ring goes up when:

- an agent hook reports it (see below) - blue: needs you, green: finished
- the program sends a terminal bell or an OSC 9 / 99 / 777 notification
- an agent without hooks goes quiet after you sent it a prompt (`rings.on_idle`)
- a process exits with an error
- anything runs `amux notify "message"` inside a pane, e.g. `make test; amux notify --done "tests done"`

Rings clear when you focus the pane (or on your first keypress, see settings).

### Claude Code

The `claude` preset starts Claude Code with `--settings` pointing at a hooks file amux writes at startup, so rings come from Claude itself (permission prompts, questions, end of turn). Nothing in `~/.claude` is touched.

To get the same for a `claude` you start by hand in a shell pane, add the output of `amux hooks claude` to `~/.claude/settings.json`. The hook does nothing outside amux.

### Desktop notifications, also over ssh

amux forwards each ring to the outer terminal as an OSC sequence (`notify.terminal`), which travels through ssh. `osc9` works in Ghostty, iTerm2 and WezTerm, `osc99` in kitty, `osc777` in foot and others. Inside tmux it uses passthrough. For anything else set `notify.command`, for example `notify-send "$AMUX_TITLE" "$AMUX_MESSAGE"`.

## Config

`~/.config/amux/config.toml`. Every key is optional. `amux config default` prints all of them. Most can be changed live in the settings overlay (`prefix s`) and saved with `s`.

Presets:

```toml
default_preset = "claude"

[[presets]]
name = "claude"
command = ["claude"]
claude_hooks = true

[[presets]]
name = "review"
command = ["claude", "--model", "opus"]
claude_hooks = true
env = { FOO = "bar" }
```

Keys:

```toml
prefix = "ctrl+a"

[keys.prefix]
split_right = ["v"]
split_down = ["s"]

[keys.direct]
next_attention = ["alt+u", "f12"]
```

## Status

Early. One process, so panes live as long as the amux window. Detach and reattach (agents keep running when ssh drops) is next.

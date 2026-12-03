<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-on-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-on-light.svg">
    <img src="assets/amux.svg" width="128" alt="amux logo">
  </picture>
</p>

<h1 align="center">amux</h1>

<p align="center">A terminal multiplexer for coding agents. Run Claude Code, Codex and friends side by side, see at a glance which one needs you, and let an agent start its own team of sub-agents in panes you can watch. Works in any terminal, also over ssh.</p>

<p align="center"><b>Install:</b> <code>curl -fsSL https://raw.githubusercontent.com/elyesghazel/amux/main/get.sh | sh</code></p>

<p align="center">
  <img src="assets/swarm.gif" width="900" alt="Claude splits a code review across three sub-agents in amux panes, waits for them and merges their findings">
</p>

<p align="center"><sub>One prompt, real Claude Code: it spawns a reviewer per file, each in its own pane, waits for all three and merges what they found.</sub></p>

- **Agents that run agents.** Every Claude in amux gets tools to start sub-agents in new panes, wait for them, read their answers and give them follow-ups. You see the whole swarm work live and can step into any pane.
- **Notification rings.** When an agent needs you (a permission prompt, a question) its pane lights up and pulses, the sidebar shows what it asked, and your terminal can raise a desktop notification, also through ssh.
- **Vertical workspace tabs** with the agent, git branch, folder and last message of each, and a tree of the sub-agents it started.
- **Splits, zoom, scrollback, mouse**, tmux-style keys with a prefix (`ctrl+b`), all rebindable.
- **Presets** for your agents: `amux claude`, `amux codex`, or pick one with `ctrl+b a`.
- **Settings in the app** (`ctrl+b s`), saved to a plain TOML file.
- **One static binary.** No daemon, no runtime, nothing to set up on the server you ssh into.

## Agents that run agents

Inside amux, Claude Code starts with an extra MCP server, `amux mcp`. It gives Claude these tools:

| tool | what it does |
|---|---|
| `spawn_agent` | start a sub-agent with a task in a new pane next to it (or in its own workspace) |
| `wait_for_agents` | block until the agents are done or need input, then return each one's final answer |
| `list_agents` | the agents it started, with state: running, working, done, needs input, exited |
| `read_agent` | an agent's last answer and the text on its screen |
| `send_to_agent` | type into an agent: a follow-up task, or the answer to its question |
| `close_agent` | stop an agent and close its pane |

So you can just ask:

```
Review src/ for bugs: one amux agent per file, then give me one combined list.
Split this migration across agents, one per service, and check their diffs when they're done.
Have an agent run the test suite in a pane while you fix the lint errors.
```

New panes tile themselves next to the agent that started them, always splitting the biggest pane along its long side. Past 6 panes (`agents.max_per_workspace`) they go to an overflow workspace, so a large swarm never squeezes your screen into slivers. The sub-agents show up as a tree under their workspace in the sidebar, the parent pane shows how many it is running, and each sub-agent's pane title starts with `↳`.

A sub-agent that finishes doesn't ring, it gets a check mark: its parent collects the result and rings when it is done. A sub-agent that is waiting on a permission prompt does ring, since that's on you.

**Guardrails**, all in `[agents]` in the config:

- `max_agents = 12` running at once, `max_depth = 2` levels of agents starting agents.
- An agent can only read and type into panes it started itself (or that its sub-agents started), unless you set `control_any = true`.
- `spawn_agent`, `send_to_agent` and `close_agent` go through Claude's normal permission prompt (`ask_before_spawn = true`). The read-only tools don't ask.
- Each sub-agent is a normal Claude Code with your settings, so it asks for permissions like any other.

The same works from a shell or a script, from inside any pane:

```sh
amux spawn -n tests "run the test suite and fix what fails"   # prints the new pane's id
amux spawn -n server -c "npm run dev"                          # any command, not only agents
amux ls                                                        # panes, state, parent
amux wait 4 5                                                  # until they're done or need you
amux read 4 --reply                                            # pane 4's last answer
amux send 4 "now add a test for the empty cart"
amux close 4
```

Other MCP clients can use the tools too: point them at `amux mcp` as a stdio server.

## Rings

A ring goes up when:

- an agent hook reports it. Blue: needs you. Green: finished.
- the program sends a terminal bell or an OSC 9 / 99 / 777 notification
- an agent without hooks goes quiet after you sent it a prompt (`rings.on_idle`)
- a process exits with an error
- anything runs `amux notify "message"` in a pane, e.g. `make test; amux notify --done "tests done"`

`ctrl+b u` (or `alt+u`) jumps to the agent that needs you, `ctrl+b i` lists every ring. A ring clears when you look at the pane.

**Claude Code** panes start with `--settings` pointing at a hooks file amux writes at startup, so rings come from Claude itself (permission prompts, questions, end of turn). Nothing in `~/.claude` is touched. For a `claude` you start by hand in a shell pane, add the output of `amux hooks claude` to `~/.claude/settings.json`; the hook does nothing outside amux.

**Desktop notifications, also over ssh.** amux forwards rings to your terminal as escape sequences (`notify.terminal`), which travel through ssh: `osc9` for Ghostty, iTerm2 and WezTerm, `osc99` for kitty, `osc777` for foot and others. Inside tmux it uses passthrough. With `notify.only_unfocused` enabled, the client suppresses these notifications while you're looking at the pane.

The daemon runs `notify.command` on every ring, including when no client is attached, and kills commands that exceed 10 seconds. The command gets `AMUX_TITLE`, `AMUX_MESSAGE`, `AMUX_RING_KIND` (`attention` or `done`), `AMUX_PANE` (pane ID), and `AMUX_WORKSPACE` (workspace name). Quote the variables when using them in a shell command. For example, set your own ntfy topic in `config.toml`:

```toml
[notify]
# Replace the URL with your own ntfy topic.
command = 'curl -fsS --data-raw "$AMUX_TITLE: $AMUX_MESSAGE" https://ntfy.example.com/your-topic'
```

## Keys

<p align="center">
  <img src="assets/demo.gif" width="800" alt="Splits, workspaces, jumping to the agent that needs you, the ring inbox and zoom, with every hotkey shown as a caption">
</p>

The prefix is `ctrl+b`, then:

| key | |
|---|---|
| `a` | launch a preset (claude, codex, shell, ...) as a workspace or split |
| `c` | new workspace |
| `\|` `-` | split right / down |
| arrows, `hjkl` | move focus (also `alt+arrows` without the prefix) |
| `HJKL` | resize |
| `z` | zoom the pane |
| `x` | close the pane |
| `1`-`9`, `n`, `p` | switch workspace (also `alt+1..9`) |
| `u` | jump to the agent that needs you (also `alt+u`) |
| `i` | ring inbox |
| `r` | rename workspace |
| `[` | scroll back (the wheel works too) |
| `s` | settings |
| `?` | help |
| `q` | quit |

Press the prefix twice to send it to the program in the pane. Recording a demo? `amux --show-keys` captions every hotkey you press, like in the GIF above.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/elyesghazel/amux/main/get.sh | sh
```

It puts a static `amux` into `~/.local/bin` (x86_64 and aarch64 Linux, no dependencies), or builds it with cargo on anything else. Run it again to update, `… | sh -s -- --uninstall` removes it.

<details>
<summary>With cargo</summary>

```sh
cargo install --git https://github.com/elyesghazel/amux
```
</details>

Then:

```sh
amux            # start with your shell
amux claude     # first workspace runs Claude Code
amux -- htop    # or any command
```

amux runs inside your terminal like tmux does, so on a server you `ssh` in and start it there. A truecolor terminal looks best.

## Run as a service

On a Linux host with systemd, install a build that supports `amux serve` at
`~/.local/bin/amux`. In the config file shown by `amux config path`, set
`exit_when_empty = false` under `[server]` so the daemon stays up after the last
pane closes:

```toml
[server]
exit_when_empty = false
```

Run these commands from the amux checkout as the user who will run the daemon:

```sh
install -Dm644 contrib/systemd/amux.service ~/.config/systemd/user/amux.service
loginctl enable-linger "$USER"
systemctl --user enable --now amux
amux ls
```

Linger keeps the user manager running after SSH logout. From an SSH session on
the same host, run `amux` to attach to the default environment and press
`ctrl+b d` to detach. `systemctl --user stop amux` also ends its panes.

For a separate environment, install `contrib/systemd/amux@.service` in the same
directory, enable it with `systemctl --user enable --now amux@work`, and attach
with `amux -L work`.

## Config

`~/.config/amux/config.toml`. Every key is optional, `amux config default` prints all of them. Most can be changed live in the settings (`ctrl+b s`) and saved with `s`.

```toml
default_preset = "claude"
prefix = "ctrl+a"

[[presets]]
name = "claude"
command = ["claude"]
claude_hooks = true

[[presets]]
name = "review"
command = ["claude", "--model", "opus"]
claude_hooks = true
env = { FOO = "bar" }

[agents]
max_agents = 8
ask_before_spawn = false

[keys.prefix]
split_right = ["v"]
split_down = ["s"]

[keys.direct]
next_attention = ["alt+u", "f12"]
```

## Status

Early, and moving. The daemon owns the panes, so clients can detach and reattach.
On a systemd host, the user service keeps the daemon running across SSH logouts.

## License

MIT

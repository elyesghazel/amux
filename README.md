<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-on-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-on-light.svg">
    <img src="assets/perch.svg" width="128" alt="perch logo">
  </picture>
</p>

<h1 align="center">perch</h1>

<p align="center"><i>amux is now perch: the old config dir and AMUX_* env vars still work for now.</i></p>

<p align="center">A terminal multiplexer for coding agents. Run Claude Code, Codex and friends side by side, see at a glance which one needs you, and let an agent start its own team of sub-agents in panes you can watch. Works in any terminal, also over ssh.</p>

<p align="center"><b>Install:</b> <code>curl -fsSL https://raw.githubusercontent.com/elyesghazel/perch/main/get.sh | sh</code></p>

<p align="center">
  <img src="assets/swarm.gif" width="900" alt="Claude splits a code review across three sub-agents in perch panes, waits for them and merges their findings">
</p>

<p align="center"><sub>One prompt, real Claude Code: it spawns a reviewer per file, each in its own pane, waits for all three and merges what they found.</sub></p>

- **Agents that run agents.** Every Claude in perch gets tools to start sub-agents in new panes, wait for them, read their answers and give them follow-ups. You see the whole swarm work live and can step into any pane.
- **Notification rings.** When an agent needs you (a permission prompt, a question) its pane lights up and pulses, the sidebar shows what it asked, and your terminal can raise a desktop notification, also through ssh.
- **Vertical workspace tabs** with the agent, git branch, folder and last message of each, and a tree of the sub-agents it started.
- **Splits, zoom, scrollback, mouse**, tmux-style keys with a prefix (`ctrl+b`), all rebindable.
- **Presets** for your agents: `perch claude`, `perch codex`, or pick one with `ctrl+b a`.
- **Settings in the app** (`ctrl+b s`), saved to a plain TOML file.
- **One static binary.** No daemon, no runtime, nothing to set up on the server you ssh into.

## Agents that run agents

Inside perch, Claude Code starts with an extra MCP server, `perch mcp`. It gives Claude these tools:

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
Review src/ for bugs: one perch agent per file, then give me one combined list.
Split this migration across agents, one per service, and check their diffs when they're done.
Have an agent run the test suite in a pane while you fix the lint errors.
```

New panes tile themselves next to the agent that started them, always splitting the biggest pane along its long side. Past 6 panes (`agents.max_per_workspace`) they go to an overflow workspace, so a large swarm never squeezes your screen into slivers. The sub-agents show up as a tree under their workspace in the sidebar, the parent pane shows how many it is running, and each sub-agent's pane title starts with `↳`.

A sub-agent that finishes doesn't ring, it gets a check mark: its parent collects the result and rings when it is done. A sub-agent that is waiting on a permission prompt does ring, since that's on you.

**Guardrails**, all in `[agents]` in the config:

- `max_agents = 12` running at once, `max_depth = 2` levels of agents starting agents.
- An agent can only read and type into panes it started itself (or that its sub-agents started), unless you set `control_any = true`.
- Each pane gets a secret `PERCH_PANE_TOKEN`, so an agent can't claim to be another pane. These guardrails keep cooperative agents in line, they are not a sandbox: anything running as you can still talk to perch as you.
- `spawn_agent`, `send_to_agent` and `close_agent` go through Claude's normal permission prompt (`ask_before_spawn = true`). The read-only tools don't ask.
- Each sub-agent is a normal Claude Code with your settings, so it asks for permissions like any other.
- `fallback = ["codex"]` continues an agent pane on another provider when its provider hits a usage limit, without a click (off by default: the pane only offers it). The other provider gets a transcript of the conversation, including tool output the old one saw (file contents, command output), so turning it on sends that to the other vendor whenever a limit hits.
- `auto_resume = true` (default) resumes an agent parked at a usage limit once the limit resets (when the provider says when, plus `resume_margin_secs = 60`), with a short continuation prompt in the same session; off, the pane only offers "Resume now".
- The **Usage** pill shows each account's 5-hour window and weekly cap as the provider reports them; agents with another program or environment (say another `CODEX_HOME`) are another account with its own row. Where Codex reports free limit resets, "Use 1 of N" spends one after a confirm and resumes the paused agents; perch never spends one by itself. Claude Code offers its free resets only in its own terminal.
- `room_turns = 4`: mention a profile in an agent thread (`@reviewer look at this`) and its reply shows there. A reply line that starts with `@handle` brings in another profile you have already mentioned in that thread, for at most this many turns before the room waits for you. `0`: agents never bring each other in.
- `handoff_at = 70` (percent of the context window): from there an agent pane offers "Continue in new thread". The agent writes a short brief (goal, what is done, decisions, open items, files, branch, pitfalls) in one turn without tools, and the brief opens in the new-task box to edit; nothing is sent until you press Send. `0` turns the offer off.
- `settle_after_days = 0`, `archive_after_days = 0`: settle or archive agent threads idle for that many days (0 turns the rule off). Pinned threads are never archived automatically; archived threads stay searchable and can be restored.

The same works from a shell or a script, from inside any pane:

```sh
perch spawn -n tests "run the test suite and fix what fails"   # prints the new pane's id
perch spawn -n server -c "npm run dev"                          # any command, not only agents
perch ls                                                        # panes, state, parent
perch wait 4 5                                                  # until they're done or need you
perch read 4 --reply                                            # pane 4's last answer
perch send 4 "now add a test for the empty cart"
perch close 4
```

Other MCP clients can use the tools too: point them at `perch mcp` as a stdio server.

**Schedules** start an agent preset with a prompt in a folder on a cron expression (local time), and keep a run history with each run's status and last message. Create them in the web client's Schedules view or from a shell outside perch:

```sh
perch schedule add -n "nightly tests" --daily 02:00 -p claude-agent --cwd ~/src/app "run the tests and summarise failures"
perch schedule add -n triage --cron "*/30 9-17 * * 1-5" -p codex-agent --cwd ~/src/app "triage new issues"
perch schedule ls                # next run and last result
perch schedule run-now 1
perch schedule rm 1
```

Scheduled agents follow the same rules as any other: their approvals wait in the inbox and nothing approves by itself. `[schedules] max_concurrent = 2` runs at once (a run whose previous run is still going is skipped and recorded), and a run missed while perch was down starts once on start-up if it is at most `missed_grace_secs = 3600` old.

**Agent profiles** are recurring roles with their own instructions. A profile is a file `profiles/NAME.toml` in perch's config folder (`~/.config/perch/profiles/reviewer.toml`):

```toml
name = "Reviewer"
avatar = "R"                 # optional, short text
model = "sonnet"             # optional
instructions = "Review the changes. Report bugs with file and line."
tools = ["Read", "Grep"]     # optional: the only built-in tools it gets, and no MCP servers
memory = "We use tabs."      # optional, added after the instructions
```

Keep the profile owned by the daemon user with permissions `0600` or stricter.

Mention it from a shell outside perch with the pane id of a thread:

```sh
perch mention 3 @reviewer "check the last commit"
```

The first mention starts a Claude session next to that thread, in its folder, and later ones go to the same session, also after the pane was closed or perch restarted. Every thread has its own session per profile. The file is read again at every start; a session whose profile is gone or invalid does not start. Profiles run on Claude only.

**Watchers** are in **Schedules** in the web client. Start with **New watcher** or turn a plain-language description into an editable draft with **Describe a watcher**. Choose a GitHub issue, review comment, CI failure, Maildir message, native webhook, cron schedule or file change as the source. Set the agent preset, working folder, prompt template, filters and run limits before enabling the watcher.

GitHub and Maildir watchers require an author allowlist. Maildir, GitHub issue and review comment watchers always ask before starting, since who wrote the current text cannot be verified. A run gets the cost limit (Claude) and a limit of 0 sub-agents at launch; the cost is the provider's estimate, which a running turn can overshoot, and a higher sub-agent limit stops the run once it is passed. Watchers and their items are hidden from view-only devices and from processes inside panes. The default **Ask in inbox** setting shows the complete prompt for each matching item. For a GitHub pull request, select **Open pull request** and use a local checkout of the watched repository that is trusted in perch (open an agent in it and press **Trust folder**). The agent commits in a separate worktree; only committed work is published, and only to a `github.com` origin that names the watched repository. With **Ask before publishing** enabled, the inbox shows the proposed result before perch pushes that commit. GitHub polling and publishing use the daemon user's authenticated `gh`.

A webhook watcher shows its secret when created or rotated. Send JSON to `POST /hook/<id>` on the daemon using either `X-Hub-Signature-256: sha256=<HMAC>` (SHA-256 over the raw body with the secret) or an `Authorization: Bearer <secret>` header. Keep the secret on the sender and use TLS when sending it across a network.

## Rings

A ring goes up when:

- an agent hook reports it. Blue: needs you. Green: finished.
- the program sends a terminal bell or an OSC 9 / 99 / 777 notification
- an agent without hooks goes quiet after you sent it a prompt (`rings.on_idle`)
- a process exits with an error
- anything runs `perch notify "message"` in a pane, e.g. `make test; perch notify --done "tests done"`

`ctrl+b u` (or `alt+u`) jumps to the agent that needs you, `ctrl+b i` lists every ring. A ring clears when you look at the pane.

**Claude Code** panes start with `--settings` pointing at a hooks file perch writes at startup, so rings come from Claude itself (permission prompts, questions, end of turn). Nothing in `~/.claude` is touched. For a `claude` you start by hand in a shell pane, add the output of `perch hooks claude` to `~/.claude/settings.json`; the hook does nothing outside perch.

**Desktop notifications, also over ssh.** perch forwards rings to your terminal as escape sequences (`notify.terminal`), which travel through ssh: `osc9` for Ghostty, iTerm2 and WezTerm, `osc99` for kitty, `osc777` for foot and others. Inside tmux it uses passthrough. With `notify.only_unfocused` enabled, the client suppresses these notifications while you're looking at the pane.

The daemon runs `notify.command` on every ring, including when no client is attached, and kills commands that exceed 10 seconds. The command gets `PERCH_TITLE`, `PERCH_MESSAGE`, `PERCH_RING_KIND` (`attention` or `done`), `PERCH_PANE` (pane ID), and `PERCH_WORKSPACE` (workspace name). Quote the variables when using them in a shell command. For example, set your own ntfy topic in `config.toml`:

```toml
[notify]
# Replace the URL with your own ntfy topic.
command = 'curl -fsS --data-raw "$PERCH_TITLE: $PERCH_MESSAGE" https://ntfy.example.com/your-topic'
```

## Keys

<p align="center">
  <img src="assets/demo.gif" width="800" alt="Splits, workspaces, jumping to the agent that needs you, the ring inbox and zoom, with every hotkey shown as a caption">
</p>

The screen is one thread and one input, with a narrow column on the left like the web's: what needs you, workspaces, rooms, and watchers at the bottom. `ctrl+k` searches everything (in a terminal pane it goes to the program; use `ctrl+b ctrl+k` there). In an agent pane `/` completes its commands and `@` files and profiles.

The prefix is `ctrl+b`, then:

| key | |
|---|---|
| `ctrl+k` | command palette (also without the prefix) |
| `tab`, `w` | walk the sidebar; `enter` opens, also a watcher's detail |
| `b` | show / hide the sidebar (also `f2`) |
| `o` | new agent prompt |
| `m`, `N` | the agent's permission mode / continue in a new thread |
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

Press the prefix twice to send it to the program in the pane. Recording a demo? `perch --show-keys` captions every hotkey you press, like in the GIF above.

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/elyesghazel/perch/main/get.sh | sh
```

It puts a static `perch` into `~/.local/bin` (x86_64 and aarch64 Linux, no dependencies), or builds it with cargo on anything else. Run it again to update, `… | sh -s -- --uninstall` removes it.

<details>
<summary>With cargo</summary>

```sh
cargo install --git https://github.com/elyesghazel/perch
```
</details>

Then:

```sh
perch            # start with your shell
perch claude     # first workspace runs Claude Code
perch -- htop    # or any command
```

perch runs inside your terminal like tmux does, so on a server you `ssh` in and start it there. A truecolor terminal looks best; 256 and 16 colours work too.

## Run as a service

On a Linux host with systemd, install a build that supports `perch serve` at
`~/.local/bin/perch`. In the config file shown by `perch config path`, set
`exit_when_empty = false` under `[server]` so the daemon stays up after the last
pane closes:

```toml
[server]
exit_when_empty = false
```

Run these commands from the perch checkout as the user who will run the daemon:

```sh
install -Dm644 contrib/systemd/perch.service ~/.config/systemd/user/perch.service
loginctl enable-linger "$USER"
systemctl --user enable --now perch
perch ls
```

Linger keeps the user manager running after SSH logout. From an SSH session on
the same host, run `perch` to attach to the default environment and press
`ctrl+b d` to detach. `systemctl --user stop perch` also ends its panes.

For a separate environment, install `contrib/systemd/perch@.service` in the same
directory, enable it with `systemctl --user enable --now perch@work`, and attach
with `perch -L work`.

### Remote access via tailscale serve

The daemon only listens on loopback and never speaks TLS itself. `tailscale serve`
terminates TLS with a valid certificate for `https://<machine>.<tailnet>.ts.net`
and forwards to it. On the server, in `~/.config/perch/config.toml`:

```toml
[server]
listen = "127.0.0.1:7878"
public_url = "https://<machine>.<tailnet>.ts.net"
```

```sh
systemctl --user restart perch
tailscale serve --bg --https=443 http://127.0.0.1:7878
perch pair --label laptop          # prints a single-use code
```

On the client:

```sh
perch pair --redeem CODE -e vps --url https://<machine>.<tailnet>.ts.net
perch -e vps
```

The client verifies the certificate against the webpki roots; there is no
insecure flag. Plain `http://` / `ws://` URLs are accepted for 127.0.0.1, ::1
and localhost only, so a device token never crosses the network unencrypted.

### Web client

With `[server] listen` set, the daemon also serves a browser client at `/`.
Open the link or scan the QR code that `perch pair` prints on the phone, pick a
device name, and the page pairs itself: the token lands in an HttpOnly cookie
that no script can read and that lasts 30 days. Pages without a cookie show how
to pair.

Release binaries carry the web client. A `cargo build` embeds `web/dist` if it
exists and a placeholder page otherwise, so node is only needed for the web
client itself:

```sh
cd web && npm ci && npm run build && cd ..
cargo build --release
```

`npm run build` type-checks, bundles with Vite and gzips the assets.

### Remote MCP connector

Claude web or ChatGPT can hand tasks to perch and check on them. Turn on the
connector, put its port on the internet over https yourself (for example
`tailscale funnel 7879`), and add a watcher with the source "Remote tasks":
it fixes the folder, agent and prompt, and every task waits for your approval
in the inbox.

```toml
[connector]
listen = "127.0.0.1:7879"              # loopback only
public_url = "https://host.tailnet.ts.net"
# redirect_hosts = ["my-client.example"]  # besides claude.ai, claude.com, chatgpt.com
```

Then run `perch connector link`, add a custom connector with the URL it prints
and enter the one-time code when asked. `perch connector ls` lists clients,
`perch connector revoke ID` signs one out.

### Dictation

Every message box in the web client and desktop app has a mic button: hold
`Ctrl+Space` to talk or tap it to toggle, `Esc` cancels; on a phone, press and
hold the mic and slide away to cancel. The text lands in the box and is only
sent when you send it, unless "send after dictation" is on in Settings.

The recording is transcribed on the daemon's host, by default with
`whisper-cli` from [whisper.cpp](https://github.com/ggml-org/whisper.cpp) on
the daemon's `PATH`, using `ggml-<size>.bin` models (`tiny`, `base`, `small`,
`medium`, `large-v3`) that you put in `~/.local/share/perch/whisper/`. perch
downloads neither. The mic shows up for paired full-scope devices only.

```toml
[dictation]
enabled = true
max_seconds = 300                     # at most 600
# models_dir = "/srv/models/whisper"
# Another engine, as an argument list (no shell). It prints the text.
# command = ["/usr/local/bin/transcribe", "{audio}", "--model", "{model}", "--lang", "{language}"]
```

perch keeps the audio in a private runtime folder only while the engine runs
and neither stores nor logs the transcript. What a custom engine does with it
is up to that engine.

### Desktop app

`desktop/` is a Tauri 2 window onto that same web client. It doesn't bundle
the web UI. It opens the URL of a daemon, local or remote, and uses the UI
served there. It is its own Cargo workspace, so a `cargo build` at the
repository root never builds it.

**Sharp text on Linux.** The web client uses the system font on Apple and
Windows and ships Inter and JetBrains Mono (OFL) for everything else, and
draws every icon as SVG, so nothing in the page is a bitmap. If text still
looks soft, as if scaled up, the window is most likely being scaled by the
compositor:

- WebKitGTK uses GTK 3, which knows only whole scale factors. Under native
  Wayland at a fractional scale (1.25, 1.5) GTK draws at 2x and the
  compositor scales it down, which stays sharp. Check that the app really runs
  on Wayland: `GDK_BACKEND=x11` (often set to work around NVIDIA issues) puts
  it on XWayland, where the compositor scales a 1x picture up and everything
  blurs. On Hyprland, `hyprctl clients` shows `xwayland: 1` for such a window.
- If XWayland is needed, set `xwayland { force_zero_scaling = true }` in
  Hyprland and start the app with `GDK_SCALE=2` (and `GDK_DPI_SCALE=0.5` if
  the UI gets too big); then use the app's own zoom (`Ctrl+=`/`Ctrl+-`) to fine-tune.
- `WEBKIT_DISABLE_DMABUF_RENDERER=1` and `WEBKIT_DISABLE_COMPOSITING_MODE=1`
  avoid blank windows on some NVIDIA drivers; if one of them is set and text
  is blurry, try without it first.
- Font rendering itself follows fontconfig: grayscale or subpixel
  antialiasing and hinting (`hintslight`) are set there, not in the page.

On Windows, WebView2 follows the per-monitor scale and needs nothing.

Dictation records through the webview. On Linux, WebKitGTK does that with
GStreamer, so the base, good and bad plugin packages have to be installed.

Linux needs the WebKitGTK development files (Debian/Ubuntu:
`libwebkit2gtk-4.1-dev libgtk-3-dev libsoup-3.0-dev`, Arch: `webkit2gtk-4.1`):

```sh
cd desktop && cargo build --release
./target/release/perch-desktop vps                  # an environment from environments.toml
./target/release/perch-desktop --url https://vps.tail1234.ts.net/#pair=CODE
./target/release/perch-desktop --url http://127.0.0.1:7878   # a local daemon with [server] listen
```

A `#pair=CODE` on the command line shows up in `ps` and the shell history, so
pair right after launching: the code works only once and expires after 5
minutes.

Without arguments it opens the `default` environment, and asks which one when
none is set. URLs follow the CLI's
rules: `https://` (or `wss://`) to any host, plain `http://` only to loopback.
`http://[::1]:PORT` works only with `[server] listen = "[::1]:PORT"`: the
daemon's `Host` allowlist holds its listen address and `localhost:PORT`.
Installers (`.deb`, AppImage, MSI) come from `cargo install tauri-cli` and
`cargo tauri build` in `desktop/`.

**Several environments.** Every environment with a `url` in
`environments.toml` sits at the top of the sidebar with its round trip, and in
a menu at the left of the status bar; click one, press `Ctrl+Alt+1` to `9`, or
pick it in the tray. Switching opens that daemon in a fresh window. If it
doesn't answer, the app says so, with the reason, on a page of its own where
you can retry or pick another: it never opens a different environment (or a
local daemon) by itself. Each daemon is paired separately; a `#pair=CODE` in
its `url` is used the first time the app opens it. Every daemon keeps its login
in a cookie store of its own, so none sees or overwrites another's (macOS needs
version 14 for that; after an update the app may ask to pair once more). New environments are added in the file; restart the app to
pick them up.

**Desktop shortcuts.** `Ctrl+T` opens the new-thread composer, `Ctrl+Tab`
moves to the next workspace (`Ctrl+Shift+Tab` goes back) and `Ctrl+W` opens
the close confirmation when viewing a workspace.

**Updates.** A daemon that advertises a different protocol opens a desktop
page with the required update and a way to retry or choose another
environment. When the daemon needs a newer desktop app, signed builds can
check again from that page. Signed builds also check at startup and ask
before installing. Update a standalone Linux binary or distro package
through its usual installer.

To enable auto-update when packaging the desktop app, merge an overlay with
`cargo tauri build --config desktop-update.json` in `desktop/`:

```json
{
  "bundle": { "createUpdaterArtifacts": true },
  "plugins": {
    "updater": {
      "pubkey": "RELEASE_SIGNING_PUBLIC_KEY",
      "endpoints": ["https://downloads.example.net/perch/latest.json"]
    }
  }
}
```

Sign the artifacts with `TAURI_SIGNING_PRIVATE_KEY` and use a Tauri CLI that
includes the package version in the signature's trusted comment. Publish
the matching platform entries in the Tauri update manifest. The feed and
any redirected downloads must use HTTPS. The desktop app accepts newer,
version-signed artifacts for the configured public key. Linux auto-update
runs from an AppImage.

The window runs the page on the daemon's own origin, so pairing works as in a
browser tab (the device token goes into the daemon's HttpOnly cookie) and the
daemon's CSP and Origin/Host checks stay exactly as they are; no extra origin
has to be allowed. The page is treated as remote content: of Tauri it gets
four commands (draw the tray, show a notification, list the environments'
names and reachability without their URLs, switch to one of those names; no
shell or file plugins), its downloads and
permission requests (camera, screen capture, location, web notifications) are
refused except for the microphone, which dictation needs and which the
daemon's page gets without a further prompt from the app (the system's own
microphone setting still applies), and it can't navigate away from the daemon's
origin. Every daemon you list can ask to switch to another (at most once every
two seconds, and never over a switch of yours that is still connecting), so
list only daemons you trust. A web link that asks for a
new window opens in the system browser, at most one per second; any other
attempt to leave is dropped. The daemon's cookie lasts 30 days, so the app
stays paired across restarts and has to pair again after that, or once its
device is revoked.

When an agent needs you or finishes and you aren't looking at its pane, the
app raises a native notification. Clicking it shows the window and opens the
pane.

The tray shows the open ring, with an amber dot and a count when an agent needs
you. Settings, Tray in the app chooses what its menu lists: the needs-you list
(default), working count, usage, latency, the next scheduled run and quick
actions. Linux needs `libayatana-appindicator3` for it; without, the app runs
without a tray. Closing the window still quits the app; agents keep running in
the daemon.

The menu is the system's own (a StatusNotifierItem menu on Linux, a Win32
menu on Windows), so it can't look exactly like screen 48. What carries over:
the order and grouping, separators, the ring icons for usage, check marks for
environments and plain text for each row. What the platform can't draw: section
headings with a count badge (they are disabled rows), text in the state
colours, a second right-aligned column (the reason or reset time follows the
name instead), and the font and surfaces of the app. On Linux the panel
(waybar, GNOME Shell, KDE) draws the menu; most panels show no tooltip on
hover and open the menu on any click, so the left click can't open the window
there.

## Config

`~/.config/perch/config.toml`. Every key is optional, `perch config default` prints all of them. Most can be changed live in the settings (`ctrl+b s`) and saved with `s`.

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

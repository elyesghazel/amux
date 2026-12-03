mod app;
mod cli;
mod config;
mod event;
mod ipc;
mod keys;
mod layout;
mod mcp;
mod proto;
mod server;
mod settings;
mod ui;
mod view;

use std::io::Write;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;

use crate::app::App;
use crate::config::Config;
use crate::event::AppEvent;
use crate::proto::ServerMsg;
use crate::server::ServerThread;

const HELP: &str = "\
amux - a terminal multiplexer for coding agents

usage:
  amux [PRESET]              start, first workspace runs PRESET (default: config)
  amux -- CMD [ARGS...]      start, first workspace runs CMD
  amux --show-keys ...       caption every hotkey you press (for demos)

agents (from inside a pane):
  amux spawn [OPTS] TASK     start an agent in a new pane, prints its id
      -n NAME  -p PRESET  --cwd DIR  -c 'SHELL CMD'  -w (own workspace)
  amux ls [--json]           panes with agent state
  amux wait [IDS] [--any] [--timeout S]
                             block until agents are done or need input
  amux read ID [--reply] [--lines N]
                             an agent's screen, or its last reply
  amux send ID TEXT [--no-enter]
  amux close ID
  amux mcp                   MCP server with these as tools (Claude panes get
                             it automatically)

  amux notify [OPTS] [MSG]   ring the pane this runs in
      --done                 green \"finished\" ring instead of attention
      --working | --clear    mark the pane busy / clear its ring
      --hook                 read a Claude Code hook payload from stdin
  amux hooks claude          print Claude Code hook settings (paste into
                             ~/.claude/settings.json to ring from any claude)
  amux config [path|default] show the config path or print the defaults
  amux --version

inside: prefix (ctrl+b) then ? for keys, s for settings, a to launch an agent.
";

fn main() {
    if let Err(e) = real_main() {
        eprintln!("amux: {e:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let dashdash = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let show_keys = args[..dashdash].iter().any(|a| a == "--show-keys");
    if show_keys {
        args.retain(|a| a != "--show-keys");
    }
    match args.first().map(String::as_str) {
        Some("-h" | "--help" | "help") => {
            print!("{HELP}");
            return Ok(());
        }
        Some("-V" | "--version") => {
            println!("amux {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("notify") => return notify_cmd(&args[1..]),
        Some("mcp") => return mcp::serve(),
        Some(c @ ("spawn" | "ls" | "list" | "read" | "send" | "wait" | "close")) => {
            return cli::run(c, &args[1..]);
        }
        Some("hooks") => {
            match args.get(1).map(String::as_str) {
                Some("claude") | None => println!(
                    "{}",
                    serde_json::to_string_pretty(&ipc::claude_hooks_json())?
                ),
                Some(other) => anyhow::bail!("no hooks for '{other}' (only claude)"),
            }
            return Ok(());
        }
        Some("config") => {
            match args.get(1).map(String::as_str) {
                Some("default") => print!("{}", toml::to_string_pretty(&Config::default())?),
                _ => println!("{}", config::config_path().display()),
            }
            return Ok(());
        }
        _ => {}
    }

    let (mut cfg, cfg_warning) = Config::load()?;
    cfg.show_keys |= show_keys;
    let start_preset = if args.first().map(String::as_str) == Some("--") {
        let cmd: Vec<String> = args[1..].to_vec();
        anyhow::ensure!(!cmd.is_empty(), "nothing after --");
        cfg.presets.retain(|p| p.name != "custom");
        cfg.presets.push(config::Preset {
            name: "custom".into(),
            command: cmd,
            claude_hooks: false,
            env: Default::default(),
        });
        "custom".to_string()
    } else if let Some(p) = args.first() {
        anyhow::ensure!(
            cfg.preset(p).is_some(),
            "no preset '{p}' (have: {})",
            cfg.presets
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        p.clone()
    } else {
        cfg.default_preset.clone()
    };

    let (server, messages) = ServerThread::start(cfg.clone(), ipc::socket_path())?;
    let mut app = App::new(cfg, server.client_sender());
    if let Some(w) = cfg_warning {
        app.flash(w, true);
    }

    let enhanced = setup_terminal(&app.cfg)?;
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal(enhanced);
        prev_hook(info);
    }));

    let result = run(&mut app, messages, &start_preset);
    restore_terminal(enhanced);
    drop(server);
    result
}

fn setup_terminal(cfg: &Config) -> Result<bool> {
    enable_raw_mode()?;
    let mut out = std::io::stdout();
    execute!(
        out,
        EnterAlternateScreen,
        EnableBracketedPaste,
        EnableFocusChange
    )?;
    if cfg.mouse {
        execute!(out, EnableMouseCapture)?;
    }
    let enhanced = cfg.keyboard_enhancement
        && crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    if enhanced {
        execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    Ok(enhanced)
}

fn restore_terminal(enhanced: bool) {
    let mut out = std::io::stdout();
    if enhanced {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        out,
        DisableMouseCapture,
        DisableBracketedPaste,
        DisableFocusChange,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
    let _ = disable_raw_mode();
}

fn run(app: &mut App, messages: mpsc::Receiver<ServerMsg>, start_preset: &str) -> Result<()> {
    let mut terminal = Terminal::new(CrosstermBackend::new(std::io::stdout()))?;
    terminal.clear()?;

    let size = terminal.size()?;
    app.layout(Rect::new(0, 0, size.width, size.height));
    let startup_id = app.new_workspace(start_preset);
    loop {
        let message = messages.recv()?;
        if let ServerMsg::Reply { id, result } = &message
            && *id == startup_id
        {
            if let Err(error) = result {
                anyhow::bail!("could not start '{start_preset}': {error}");
            }
            app.handle_message(message);
            break;
        }
        app.handle_message(message);
    }

    let (tx, rx) = mpsc::channel();
    let messages_tx = tx.clone();
    std::thread::spawn(move || {
        for message in messages {
            if messages_tx.send(AppEvent::Server(message)).is_err() {
                return;
            }
        }
        let _ = messages_tx.send(AppEvent::ServerDisconnected);
    });
    std::thread::spawn(move || {
        while let Ok(ev) = crossterm::event::read() {
            if tx.send(AppEvent::Input(ev)).is_err() {
                break;
            }
        }
    });

    let mut dirty = true;
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    loop {
        if dirty && last_draw.elapsed() >= Duration::from_millis(12) {
            let size = terminal.size()?;
            app.layout(Rect::new(0, 0, size.width, size.height));
            terminal.draw(|f| app.with_scrollback(|app| ui::draw(f, app)))?;
            last_draw = Instant::now();
            dirty = false;
        }
        if !app.out.is_empty() {
            let out = std::mem::take(&mut app.out);
            let backend = terminal.backend_mut();
            backend.write_all(&out)?;
            backend.flush()?;
        }

        let wait = if dirty {
            Duration::from_millis(12).saturating_sub(last_draw.elapsed())
        } else if app.animating() {
            Duration::from_millis(60)
        } else {
            Duration::from_millis(500)
        };
        match rx.recv_timeout(wait) {
            Ok(ev) => {
                app.handle(ev);
                // Drain the backlog (fast output) before the next frame.
                let deadline = Instant::now() + Duration::from_millis(8);
                while Instant::now() < deadline {
                    match rx.try_recv() {
                        Ok(ev) => app.handle(ev),
                        Err(_) => break,
                    }
                }
                dirty = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if app.tick() || app.animating() {
            dirty = true;
        }
        if app.quit {
            break;
        }
    }
    Ok(())
}

fn notify_cmd(args: &[String]) -> Result<()> {
    if args.iter().any(|a| a == "--hook") {
        return ipc::notify_from_hook();
    }
    let mut kind = "attention";
    let mut words = vec![];
    for a in args {
        match a.as_str() {
            "--done" => kind = "done",
            "--working" => kind = "working",
            "--clear" => kind = "clear",
            "--attention" => kind = "attention",
            other => words.push(other.to_string()),
        }
    }
    let pane = std::env::var("AMUX_PANE").ok().and_then(|p| p.parse().ok());
    let message = (!words.is_empty()).then(|| words.join(" "));
    ipc::send(&ipc::NotifyMsg {
        pane,
        kind: kind.into(),
        title: None,
        message,
        hook: false,
        reply: None,
    })
}

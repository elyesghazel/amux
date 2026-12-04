//! Drawing. Pure function of App state.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

use crate::app::{App, Confirm, ModeTarget, Overlay, SideRow, WsState};
use crate::chat::{self, BYPASS};
use crate::config::shorten_path;
use crate::keys::describe;
use crate::layout::inner;
use crate::proto::RingKind;
use crate::settings;
use crate::view::PaneView;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn secs(app: &App) -> f32 {
    app.started.elapsed().as_secs_f32()
}

fn spinner(app: &App) -> &'static str {
    if app.now_ms.is_some() {
        return SPINNER[0];
    }
    SPINNER[((secs(app) * 12.0) as usize) % SPINNER.len()]
}

fn lerp(a: Color, b: Color, t: f32) -> Color {
    match (a, b) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => {
            let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
            Color::Rgb(m(r1, r2), m(g1, g2), m(b1, b2))
        }
        _ => {
            if t < 0.5 {
                a
            } else {
                b
            }
        }
    }
}

/// The attention ring color, pulsing if enabled.
fn ring_color(app: &App) -> Color {
    if !app.cfg.rings.pulse {
        return app.pal.attention;
    }
    let t = ((secs(app) * std::f32::consts::TAU / 1.4).sin() + 1.0) / 2.0;
    lerp(app.pal.attention, app.pal.border, t * 0.75)
}

fn border_type(app: &App) -> BorderType {
    match app.cfg.theme.border_style.as_str() {
        "plain" => BorderType::Plain,
        "thick" => BorderType::Thick,
        "double" => BorderType::Double,
        _ => BorderType::Rounded,
    }
}

pub fn trunc(s: &str, w: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if used + cw > w {
            if w > 0 {
                out.pop();
                out.push('…');
            }
            return out;
        }
        used += cw;
        out.push(c);
    }
    out
}

pub fn draw(f: &mut Frame, app: &App) {
    let area = f.area();
    let pal = &app.pal;
    f.render_widget(
        Block::default().style(Style::default().bg(pal.canvas).fg(pal.text)),
        area,
    );
    draw_top(f, app, app.top_area);
    if let Some(sb) = app.sidebar_area
        && !app.narrow
    {
        draw_sidebar(f, app, sb);
    }
    if app.home_open() {
        draw_home(f, app, app.main_area);
    } else {
        for (id, rect) in &app.pane_rects {
            if let Some(p) = app.views.get(id) {
                if p.meta.agent.is_some() {
                    draw_agent_pane(f, app, p, *rect);
                } else {
                    draw_pane(f, app, p, *rect);
                }
            }
        }
    }
    // Narrow: the sidebar is a peek over the panes.
    if let Some(sb) = app.sidebar_area
        && app.narrow
    {
        f.render_widget(Clear, sb);
        draw_sidebar(f, app, sb);
    }
    draw_status(f, app, app.status_area);
    draw_overlay(f, app);
    draw_caption(f, app);
}

/// The top bar: the open-ring mark, where you are, the branch.
fn draw_top(f: &mut Frame, app: &App, area: Rect) {
    if area.height == 0 {
        return;
    }
    let pal = &app.pal;
    let bg = Style::default().bg(pal.sidebar_bg);
    let mut left = vec![
        Span::styled(
            " ◯ ",
            Style::default().fg(pal.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            "perch",
            Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
        ),
        Span::raw("   "),
    ];
    let focus = app.focused().and_then(|id| app.views.get(&id));
    let project = focus
        .and_then(|p| p.meta.project.as_ref())
        .and_then(|p| p.file_name())
        .map(|n| chat_clean(&n.to_string_lossy()))
        .unwrap_or_else(|| {
            if app.env.is_empty() {
                "perch".into()
            } else {
                chat_clean(&app.env)
            }
        });
    if app.home_open() {
        left.push(Span::styled(project, Style::default().fg(pal.muted)));
        left.push(Span::styled(" / ", Style::default().fg(pal.border)));
        left.push(Span::styled(
            if app.home.continue_from.is_some() {
                "Continue in a new thread"
            } else {
                "New agent"
            },
            Style::default().fg(pal.text),
        ));
    } else if app.ws().is_some() {
        left.push(Span::styled(project, Style::default().fg(pal.muted)));
        left.push(Span::styled(" / ", Style::default().fg(pal.border)));
        left.push(Span::styled(
            chat_clean(&app.ws_name(app.active)),
            Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
        ));
        if let Some(b) = focus.and_then(|p| p.meta.branch.as_ref()) {
            left.push(Span::styled(
                format!("   ⎇ {}", chat_clean(b)),
                Style::default().fg(pal.muted),
            ));
        }
        if let Some(c) = focus.and_then(|p| p.meta.cwd.as_ref()) {
            left.push(Span::styled(
                format!("  {}", chat_clean(&shorten_path(c))),
                Style::default().fg(pal.muted),
            ));
        }
    }
    let right = Line::from(Span::styled(
        format!("{} ? keys ", describe(&app.cfg.prefix)),
        Style::default().fg(pal.muted),
    ))
    .right_aligned();
    f.render_widget(Paragraph::new(Line::from(left)).style(bg), area);
    f.render_widget(Paragraph::new(right), area);
}

fn chat_clean(s: &str) -> String {
    crate::markdown::clean(s)
}

/// The show_keys caption: the keys just pressed as keycaps and what they did, like a subtitle.
fn draw_caption(f: &mut Frame, app: &App) {
    use unicode_width::UnicodeWidthStr;
    let Some((chords, label, _)) = &app.caption else {
        return;
    };
    let pal = &app.pal;
    enum Item<'a> {
        Cap(&'a str),
        Text(String, Style),
    }
    let sep = Style::default().fg(pal.muted);
    let mut items = vec![];
    for (i, chord) in chords.iter().enumerate() {
        if i > 0 {
            items.push(Item::Text(" then ".into(), sep));
        }
        for (j, cap) in chord.iter().enumerate() {
            if j > 0 {
                items.push(Item::Text(" + ".into(), sep));
            }
            items.push(Item::Cap(cap));
        }
    }
    if label.is_empty() && app.prefix_armed {
        items.push(Item::Text(" then …".into(), sep));
    } else if !label.is_empty() {
        items.push(Item::Text(
            format!("   {label}"),
            Style::default().add_modifier(Modifier::BOLD),
        ));
    }
    let width = |it: &Item| match it {
        Item::Cap(c) => c.width() as u16 + 4,
        Item::Text(t, _) => t.width() as u16,
    };
    let area = app.area;
    let total: u16 = items.iter().map(width).sum::<u16>() + 4;
    let w = total.min(area.width);
    let panel = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.bottom().saturating_sub(7),
        width: w,
        height: 5,
    };
    f.render_widget(Clear, panel);
    f.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(pal.border))
            .style(Style::default().bg(pal.sidebar_bg)),
        panel,
    );
    let mut x = panel.x + 2;
    let y = panel.y + 1;
    for it in &items {
        let iw = width(it);
        if x + iw > panel.right().saturating_sub(1) {
            break;
        }
        match it {
            Item::Cap(c) => {
                let r = Rect {
                    x,
                    y,
                    width: iw,
                    height: 3,
                };
                let cap = Paragraph::new(Span::styled(
                    *c,
                    Style::default().fg(pal.accent).add_modifier(Modifier::BOLD),
                ))
                .alignment(Alignment::Center)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(Style::default().fg(pal.accent)),
                );
                f.render_widget(cap, r);
            }
            Item::Text(t, st) => {
                f.render_widget(
                    Paragraph::new(Span::styled(t.as_str(), *st)),
                    Rect {
                        x,
                        y: y + 1,
                        width: iw,
                        height: 1,
                    },
                );
            }
        }
        x += iw;
    }
}

fn draw_sidebar(f: &mut Frame, app: &App, area: Rect) {
    let pal = &app.pal;
    let bg = Style::default().bg(pal.sidebar_bg);
    f.render_widget(Block::default().style(bg), area);
    let left = app.cfg.sidebar.position != "right";
    let sep_x = if left {
        area.x + area.width - 1
    } else {
        area.x
    };
    let buf = f.buffer_mut();
    for y in area.y..area.y + area.height {
        if let Some(c) = buf.cell_mut((sep_x, y)) {
            c.set_symbol("│")
                .set_style(Style::default().fg(pal.border).bg(pal.sidebar_bg));
        }
    }
    let content = Rect {
        x: if left { area.x } else { area.x + 1 },
        width: area.width.saturating_sub(1),
        ..area
    };
    let w = content.width as usize;
    let muted = Style::default().fg(pal.muted);
    let row = |f: &mut Frame, y: u16, line: Line| {
        f.render_widget(
            Paragraph::new(line).style(bg),
            Rect {
                y,
                height: 1,
                ..content
            },
        );
    };
    row(
        f,
        content.y,
        Line::from(vec![
            Span::styled(" + New agent", Style::default().fg(pal.text)),
            Span::styled(format!("  {} o", describe(&app.cfg.prefix)), muted),
        ]),
    );
    let bottom = content.y + content.height;
    let mut y = content.y + 2;
    for r in app.sidebar_rows() {
        if y >= bottom.saturating_sub(1) {
            break;
        }
        let line = match r {
            SideRow::Group(label) => {
                let st = if label == "Needs you" {
                    Style::default()
                        .fg(pal.attention)
                        .add_modifier(Modifier::BOLD)
                } else {
                    muted.add_modifier(Modifier::BOLD)
                };
                Line::from(Span::styled(format!(" {label}"), st))
            }
            SideRow::Project(label) => Line::from(vec![
                Span::styled(" ▾ ", muted),
                Span::styled(
                    trunc(&label, w.saturating_sub(4)),
                    Style::default().fg(pal.text2),
                ),
            ]),
            SideRow::Gap => Line::default(),
            SideRow::Message(i) => {
                let (m, ring) = app.ws_message(i).unwrap_or(("", false));
                let st = if ring {
                    Style::default().fg(pal.attention)
                } else {
                    muted
                };
                Line::from(Span::styled(
                    format!("     {}", trunc(&chat_clean(m), w.saturating_sub(6))),
                    st.add_modifier(Modifier::ITALIC),
                ))
            }
            SideRow::Ws(i) => {
                let active = i == app.active;
                let (dot, dot_style) = match app.ws_state(i) {
                    WsState::Attention => ("●", Style::default().fg(ring_color(app))),
                    WsState::Done => ("●", Style::default().fg(pal.done)),
                    WsState::Working => (spinner(app), Style::default().fg(pal.working)),
                    WsState::Error => ("✕", Style::default().fg(pal.error)),
                    WsState::Idle => ("○", muted),
                };
                let bypass = app.ws_panes(i).iter().any(|id| {
                    app.agent_meta(*id)
                        .is_some_and(|a| a.permission_mode == BYPASS)
                });
                let branch = app
                    .views
                    .get(&app.workspaces[i].focus)
                    .and_then(|p| p.meta.branch.clone())
                    .filter(|_| app.cfg.sidebar.show_branch)
                    .map(|b| format!(" ⎇ {}", chat_clean(&b)))
                    .unwrap_or_default();
                let name_w = w.saturating_sub(6 + if bypass { 2 } else { 0 });
                let name = trunc(&chat_clean(&app.ws_name(i)), name_w);
                let rest =
                    name_w.saturating_sub(unicode_width::UnicodeWidthStr::width(name.as_str()));
                let mut spans = vec![
                    if active {
                        Span::styled("▌", Style::default().fg(pal.accent))
                    } else {
                        Span::raw(" ")
                    },
                    Span::raw("  "),
                    Span::styled(dot, dot_style),
                    Span::raw(" "),
                    Span::styled(
                        name,
                        if active {
                            Style::default().fg(pal.text).add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(pal.text2)
                        },
                    ),
                ];
                if bypass {
                    spans.push(Span::styled(
                        " ⚠",
                        Style::default().fg(pal.error).add_modifier(Modifier::BOLD),
                    ));
                }
                spans.push(Span::styled(trunc(&branch, rest), muted));
                Line::from(spans)
            }
            SideRow::Pane { ws, id, depth } => {
                let Some(p) = app.views.get(&id) else {
                    continue;
                };
                let (icon, ist) = agent_icon(app, p);
                let focused =
                    app.workspaces.get(ws).is_some_and(|w| w.focus == id) && ws == app.active;
                let indent = "  ".repeat(depth.min(4));
                let lead = if depth > 1 { "↳ " } else { "" };
                let mut spans = vec![
                    Span::raw(format!(" {indent}")),
                    Span::styled(lead, muted),
                    Span::styled(icon, ist),
                    Span::raw(" "),
                ];
                let bypass = p
                    .meta
                    .agent
                    .as_ref()
                    .is_some_and(|a| a.permission_mode == BYPASS);
                let tw = w.saturating_sub(indent.len() + 5 + if bypass { 2 } else { 0 });
                spans.push(Span::styled(
                    trunc(&chat_clean(p.title()), tw),
                    if focused {
                        Style::default().fg(pal.text).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(pal.text2)
                    },
                ));
                if bypass {
                    spans.push(Span::styled(
                        " ⚠",
                        Style::default().fg(pal.error).add_modifier(Modifier::BOLD),
                    ));
                }
                Line::from(spans)
            }
        };
        row(f, y, line);
        y += 1;
    }
    if content.height > 6 {
        row(
            f,
            bottom - 1,
            Line::from(Span::styled(
                trunc(
                    &format!(" {} b hide · ? keys", describe(&app.cfg.prefix)),
                    w,
                ),
                muted,
            )),
        );
    }
}

/// State icon for an agent row: spinner, ring dot, cross.
fn agent_icon(app: &App, p: &PaneView) -> (&'static str, Style) {
    use crate::proto::AgentState::*;
    let pal = &app.pal;
    match (&p.meta.ring, p.meta.state) {
        (Some(r), _) if r.kind == RingKind::Attention => {
            ("●", Style::default().fg(ring_color(app)))
        }
        (_, NeedsInput) => ("●", Style::default().fg(pal.attention)),
        (_, Exited) if p.meta.exited.is_some_and(|c| c != 0) => {
            ("✕", Style::default().fg(pal.error))
        }
        (_, Exited) => ("✓", Style::default().fg(pal.muted)),
        (_, Done) => ("✓", Style::default().fg(pal.done)),
        // A restored agent waits in Starting for its next prompt: idle, as
        // in the sidebar, until it is busy.
        _ if p.meta.working
            || p.meta.state == Working
            || (p.meta.state == Starting && p.meta.agent.as_ref().is_none_or(|a| a.busy)) =>
        {
            (spinner(app), Style::default().fg(pal.working))
        }
        _ => ("○", Style::default().fg(pal.muted)),
    }
}

fn draw_pane(f: &mut Frame, app: &App, p: &PaneView, rect: Rect) {
    let pal = &app.pal;
    let focused = app.focused() == Some(p.meta.id);
    let scroll = app.scroll_offset(p.meta.id);
    let (color, ringing) = match &p.meta.ring {
        Some(r) if r.kind == RingKind::Attention => (ring_color(app), true),
        Some(_) => (pal.done, true),
        None if p.meta.exited.is_some_and(|c| c != 0) => (pal.error, false),
        None if focused => (pal.accent, false),
        None => (pal.border, false),
    };
    let btype = if ringing {
        BorderType::Thick
    } else {
        border_type(app)
    };

    let mut title = vec![Span::raw(" ")];
    if p.meta.working {
        title.push(Span::styled(
            format!("{} ", spinner(app)),
            Style::default().fg(pal.working),
        ));
    } else if let Some(r) = &p.meta.ring {
        title.push(Span::styled(
            "● ",
            Style::default().fg(if r.kind == RingKind::Attention {
                ring_color(app)
            } else {
                pal.done
            }),
        ));
    }
    let tstyle = if focused {
        Style::default().fg(pal.accent).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(pal.muted)
    };
    if p.meta.parent.is_some() {
        title.push(Span::styled("↳ ", Style::default().fg(pal.muted)));
    }
    title.push(Span::styled(
        trunc(
            &chat_clean(p.title()),
            rect.width.saturating_sub(6) as usize / 2,
        ),
        tstyle,
    ));
    let kids = app.child_count(p.meta.id);
    if kids > 0 {
        title.push(Span::styled(
            format!(" · {kids} agent{}", if kids == 1 { "" } else { "s" }),
            Style::default().fg(pal.working),
        ));
    }
    if app.is_zoomed(p.meta.id) {
        title.push(Span::styled(" ZOOM", Style::default().fg(pal.working)));
    }
    title.push(Span::raw(" "));

    let mut right = String::new();
    if let Some(c) = &p.meta.cwd {
        right.push_str(&chat_clean(&shorten_path(c)));
    }
    if let Some(b) = &p.meta.branch {
        right.push_str(&format!("  {}", chat_clean(b)));
    }
    let right_w =
        (rect.width as usize).saturating_sub(title.iter().map(|s| s.width()).sum::<usize>() + 6);

    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(btype)
        .border_style(Style::default().fg(color))
        .title(Line::from(title))
        .title(
            Line::from(Span::styled(
                format!(" {} ", trunc(&right, right_w)),
                Style::default().fg(pal.muted),
            ))
            .right_aligned(),
        );
    if let Some(r) = &p.meta.ring {
        let c = if r.kind == RingKind::Attention {
            ring_color(app)
        } else {
            pal.done
        };
        block = block.title_bottom(Line::from(Span::styled(
            format!(
                " {} ",
                trunc(
                    &chat_clean(&r.message),
                    (rect.width as usize).saturating_sub(4)
                )
            ),
            Style::default().fg(c),
        )));
    }
    if let Some(code) = p.meta.exited {
        block = block.title_bottom(
            Line::from(Span::styled(
                format!(" exited {code} · {} x closes ", describe(&app.cfg.prefix)),
                Style::default().fg(pal.error),
            ))
            .right_aligned(),
        );
    } else if scroll > 0 {
        block = block.title_bottom(
            Line::from(Span::styled(
                format!(" ↑ {scroll} lines · q to leave "),
                Style::default().fg(pal.working),
            ))
            .right_aligned(),
        );
    }
    f.render_widget(block, rect);

    let ir = inner(rect);
    render_screen(f.buffer_mut(), ir, p.parser.screen());

    let overlay_open = !matches!(app.overlay, Overlay::None);
    let screen = p.parser.screen();
    if focused && !overlay_open && scroll == 0 && !screen.hide_cursor() && p.meta.exited.is_none() {
        let (row, col) = screen.cursor_position();
        if row < ir.height && col < ir.width {
            f.set_cursor_position((ir.x + col, ir.y + row));
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// A structured agent pane: header with mode and meter, the chat, the composer.
fn draw_agent_pane(f: &mut Frame, app: &App, p: &PaneView, rect: Rect) {
    let pal = &app.pal;
    let Some(meta) = p.meta.agent.as_ref() else {
        return;
    };
    let focused = app.focused() == Some(p.meta.id);
    let color = match &p.meta.ring {
        Some(r) if r.kind == RingKind::Attention => ring_color(app),
        Some(_) => pal.done,
        None if meta.permission_mode == BYPASS => pal.error,
        None if focused => pal.accent,
        None => pal.border,
    };
    let (icon, ist) = agent_icon(app, p);
    let meter = chat::meter(meta);
    let chip = chat::mode_chip(&meta.provider, &meta.permission_mode, pal);
    let provider = format!(" · {}", chat::provider_name(&meta.provider));
    // The title gives way first, then the meter: the mode chip always shows.
    let fixed = 8 + chip.width() + provider.len();
    let meter = if fixed + meter.len() + 12 > rect.width as usize {
        String::new()
    } else {
        meter
    };
    let title_w = (rect.width as usize)
        .saturating_sub(fixed + meter.len() + 4)
        .max(4);
    let mut title = vec![
        Span::raw(" "),
        Span::styled(format!("{icon} "), ist),
        Span::styled(
            trunc(&chat_clean(p.title()), title_w),
            if focused {
                Style::default().fg(pal.text).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(pal.text2)
            },
        ),
        Span::styled(provider, Style::default().fg(pal.muted)),
        Span::raw(" "),
        chip,
        Span::raw(" "),
    ];
    if app.is_zoomed(p.meta.id) {
        title.push(Span::styled("ZOOM ", Style::default().fg(pal.working)));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(if p.meta.ring.is_some() {
            BorderType::Thick
        } else {
            border_type(app)
        })
        .border_style(Style::default().fg(color))
        .title(Line::from(title))
        .title(
            Line::from(Span::styled(
                if meter.is_empty() {
                    String::new()
                } else {
                    format!(" {meter} ")
                },
                Style::default().fg(pal.muted),
            ))
            .right_aligned(),
        );
    f.render_widget(block, rect);
    let ir = inner(rect);
    if ir.height < 3 || ir.width < 8 {
        return;
    }
    let empty = crate::chat::ChatUi::default();
    let ui = app.chats.get(&p.meta.id).unwrap_or(&empty);
    let draft_lines: Vec<String> = ui.draft.split('\n').map(chat_clean).collect();
    let draft_h = (draft_lines.len() as u16).clamp(1, 4);
    let composer_h = (draft_h + 2).min(ir.height.saturating_sub(1));
    let chat_area = Rect {
        height: ir.height - composer_h,
        ..ir
    };
    let comp = Rect {
        y: ir.y + chat_area.height,
        height: composer_h,
        ..ir
    };

    let events = app
        .logs
        .get(&p.meta.id)
        .map(|l| l.events.as_slice())
        .unwrap_or(&[]);
    let items = chat::items(events);
    let cx = chat::Ctx {
        pal,
        width: chat_area.width.saturating_sub(1) as usize,
        now_ms: app.now_ms.unwrap_or_else(now_ms),
        spinner: spinner(app),
        focused,
    };
    let lines = chat::render(&items, Some(meta), ui, &cx);
    let h = chat_area.height as usize;
    let max_scroll = lines.len().saturating_sub(h);
    let scroll = ui.scroll.min(max_scroll);
    let end = lines.len() - scroll;
    let start = end.saturating_sub(h);
    let shown: Vec<Line> = lines[start..end].to_vec();
    if shown.is_empty() {
        f.render_widget(
            Paragraph::new(Span::styled(
                format!("Message {} to start.", chat::provider_name(&meta.provider)),
                Style::default().fg(pal.muted),
            )),
            chat_area,
        );
    } else {
        f.render_widget(Paragraph::new(shown), chat_area);
    }
    if scroll > 0 {
        f.render_widget(
            Paragraph::new(Span::styled(
                format!(" ↓ {scroll} more lines · esc to the end "),
                Style::default().fg(pal.working),
            ))
            .alignment(Alignment::Right),
            Rect {
                y: chat_area.y + chat_area.height.saturating_sub(1),
                height: 1,
                ..chat_area
            },
        );
    }

    // The composer.
    let sep = Line::from(Span::styled(
        "─".repeat(comp.width as usize),
        Style::default().fg(pal.border),
    ));
    let request = chat::open_request(meta).is_some();
    let answering = request && !ui.typing;
    let muted = Style::default().fg(pal.muted);
    let mut cl = vec![sep];
    if answering {
        cl.push(Line::from(Span::styled(
            "Answer the request above, or Tab to write to the agent instead.",
            Style::default().fg(pal.attention),
        )));
    } else if ui.draft.is_empty() {
        let briefing = meta.brief.as_ref().is_some_and(|b| b.state != "ready");
        cl.push(Line::from(vec![
            Span::styled("› ", Style::default().fg(pal.accent)),
            Span::styled(
                if briefing {
                    "Writing the handoff brief".to_string()
                } else if meta.running {
                    format!("Message {}", meta.provider)
                } else {
                    format!("Message {} (restarts it)", meta.provider)
                },
                muted,
            ),
        ]));
    } else {
        let skip = draft_lines.len().saturating_sub(draft_h as usize);
        for (n, l) in draft_lines.iter().skip(skip).enumerate() {
            cl.push(Line::from(vec![
                Span::styled(
                    if n == 0 && skip == 0 { "› " } else { "  " },
                    Style::default().fg(pal.accent),
                ),
                Span::styled(l.clone(), Style::default().fg(pal.text)),
            ]));
        }
    }
    let k = |s: &str| Span::styled(s.to_string(), Style::default().fg(pal.accent));
    let pre = describe(&app.cfg.prefix);
    let mut hint = vec![
        chat::mode_chip(&meta.provider, &meta.permission_mode, pal),
        Span::raw(" "),
    ];
    if answering {
        hint.extend([
            k("y"),
            Span::styled(" allow ", muted),
            k("n"),
            Span::styled(" deny ", muted),
            k("v"),
            Span::styled(" full input", muted),
        ]);
    } else {
        hint.extend([
            k("enter"),
            Span::styled(" send ", muted),
            k("shift+tab"),
            Span::styled(" mode ", muted),
            k("↑"),
            Span::styled(" tools ", muted),
            k(&format!("{pre} m")),
            Span::styled(" modes ", muted),
            k(&format!("{pre} N")),
            Span::styled(" new thread", muted),
        ]);
        if meta.busy {
            hint.extend([Span::raw(" "), k("ctrl+c"), Span::styled(" stop", muted)]);
        }
    }
    let hint_y = comp.y + comp.height - 1;
    f.render_widget(
        Paragraph::new(cl),
        Rect {
            height: comp.height.saturating_sub(1),
            ..comp
        },
    );
    f.render_widget(
        Paragraph::new(Line::from(hint)),
        Rect {
            y: hint_y,
            height: 1,
            ..comp
        },
    );
    let overlay_open = !matches!(app.overlay, Overlay::None);
    if focused && !answering && !overlay_open {
        let last = draft_lines
            .last()
            .map(|l| unicode_width::UnicodeWidthStr::width(l.as_str()))
            .unwrap_or(0);
        let row = comp.y + draft_h.min(draft_lines.len() as u16).max(1);
        let col = if ui.draft.is_empty() {
            2
        } else {
            2 + last as u16
        };
        if col < comp.width {
            f.set_cursor_position((comp.x + col, row));
        }
    }
}

/// The home prompt (screen 01), or a new thread's brief (screen 19).
fn draw_home(f: &mut Frame, app: &App, area: Rect) {
    let pal = &app.pal;
    let h = &app.home;
    let w = area.width.saturating_sub(4).min(80);
    let lines_n = h
        .prompt
        .split('\n')
        .count()
        .clamp(3, if h.continue_from.is_some() { 12 } else { 6 }) as u16;
    let sub_h: u16 = if h.was.is_some() { 4 } else { 2 };
    let total = lines_n + 7 + sub_h;
    let r = Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + area.height.saturating_sub(total) / 3,
        width: w,
        height: total.min(area.height),
    };
    f.render_widget(Clear, r);
    f.render_widget(Block::default().style(Style::default().bg(pal.canvas)), r);
    let muted = Style::default().fg(pal.muted);
    let (head, sub) = match h.continue_from {
        Some(from) => (
            "Continue in a new thread".to_string(),
            format!(
                "Brief from {}, written by the agent: check it, edit anything, then ctrl+s. The old thread stays as it is until then.{}",
                app.views
                    .get(&from)
                    .map(|p| chat_clean(p.title()))
                    .unwrap_or_default(),
                match &h.was {
                    Some(was) => format!(
                        " It ran in {}: this one starts in {}. Pick {} again to use it.",
                        chat::mode_label(&h.provider, was),
                        chat::mode_label(&h.provider, &h.mode),
                        chat::mode_label(&h.provider, was),
                    ),
                    None => String::new(),
                }
            ),
        ),
        None => (
            "What should an agent work on?".to_string(),
            format!(
                "It starts in the folder below. You can close the terminal, it keeps running on {}.",
                if app.env.is_empty() {
                    "the daemon".into()
                } else {
                    chat_clean(&app.env)
                }
            ),
        ),
    };
    let mut y = r.y;
    let put = |f: &mut Frame, y: u16, height: u16, p: Paragraph| {
        if y + height <= r.y + r.height {
            f.render_widget(p, Rect { y, height, ..r });
        }
    };
    put(
        f,
        y,
        1,
        Paragraph::new(Span::styled(
            head,
            Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
        )),
    );
    y += 1;
    put(
        f,
        y,
        sub_h,
        Paragraph::new(Span::styled(sub, muted)).wrap(Wrap { trim: true }),
    );
    y += sub_h + 1;
    let focus = |n: usize| if h.field == n { pal.accent } else { pal.border };
    let prompt: Vec<Line> = if h.prompt.is_empty() {
        vec![Line::from(Span::styled(
            "Describe the task. Shift+Enter for a new line.",
            muted,
        ))]
    } else {
        let all: Vec<&str> = h.prompt.split('\n').collect();
        all[all.len().saturating_sub(lines_n as usize)..]
            .iter()
            .map(|l| Line::from(Span::styled(chat_clean(l), Style::default().fg(pal.text))))
            .collect()
    };
    let pbox = Rect {
        y,
        height: lines_n + 2,
        ..r
    };
    if pbox.bottom() <= r.bottom() {
        f.render_widget(
            Paragraph::new(prompt).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(focus(0)))
                    .style(Style::default().bg(pal.raised)),
            ),
            pbox,
        );
        if h.field == 0 && matches!(app.overlay, Overlay::None) {
            let last = h.prompt.split('\n').next_back().unwrap_or("");
            let n = h.prompt.split('\n').count().min(lines_n as usize) as u16;
            let col = unicode_width::UnicodeWidthStr::width(chat_clean(last).as_str()) as u16;
            if col + 2 < pbox.width {
                f.set_cursor_position((pbox.x + 1 + col, pbox.y + n.max(1)));
            }
        }
    }
    y += lines_n + 2;
    let chip = |n: usize, label: Span<'static>| -> Vec<Span<'static>> {
        let mark = if h.field == n { "▸" } else { " " };
        vec![
            Span::styled(mark, Style::default().fg(pal.accent)),
            label,
            Span::raw("  "),
        ]
    };
    let folder = if h.folder.is_empty() {
        "Pick a folder".to_string()
    } else {
        chat_clean(&shorten_path(std::path::Path::new(&h.folder)))
    };
    let mut chips = vec![];
    chips.extend(chip(
        1,
        Span::styled(
            format!("⌂ {folder}"),
            Style::default().fg(if h.field == 1 { pal.text } else { pal.text2 }),
        ),
    ));
    chips.extend(chip(
        2,
        Span::styled(
            format!(
                "{} {}",
                chat::provider_name(&h.provider),
                h.model
                    .as_deref()
                    .map(chat_clean)
                    .unwrap_or_else(|| "default model".into())
            ),
            Style::default().fg(if h.field == 2 { pal.text } else { pal.text2 }),
        ),
    ));
    chips.extend(chip(3, chat::mode_chip(&h.provider, &h.mode, pal)));
    put(f, y, 1, Paragraph::new(Line::from(chips)));
    y += 2;
    let k = |s: &str| Span::styled(s.to_string(), Style::default().fg(pal.accent));
    let start = if h.continue_from.is_some() {
        "ctrl+s"
    } else {
        "enter"
    };
    let mut hint = vec![
        k(start),
        Span::styled(" start  ", muted),
        k("tab"),
        Span::styled(" next field  ", muted),
        k("shift+tab"),
        Span::styled(" mode  ", muted),
    ];
    if !app.workspaces.is_empty() {
        hint.extend([k("esc"), Span::styled(" close", muted)]);
    }
    put(f, y, 1, Paragraph::new(Line::from(hint)));
}

fn conv(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Draws the PTY grid from the top left. Another client may own the PTY size:
/// a larger grid is clipped to `area`, a smaller one is padded with blanks.
fn render_screen(buf: &mut Buffer, area: Rect, screen: &vt100::Screen) {
    for row in 0..area.height {
        for col in 0..area.width {
            let Some(out) = buf.cell_mut((area.x + col, area.y + row)) else {
                continue;
            };
            let Some(cell) = screen.cell(row, col) else {
                out.reset();
                continue;
            };
            if cell.is_wide_continuation() {
                out.reset();
                continue;
            }
            let mut style = Style::default()
                .fg(conv(cell.fgcolor()))
                .bg(conv(cell.bgcolor()));
            let mut m = Modifier::empty();
            if cell.bold() {
                m |= Modifier::BOLD;
            }
            if cell.dim() {
                m |= Modifier::DIM;
            }
            if cell.italic() {
                m |= Modifier::ITALIC;
            }
            if cell.underline() {
                m |= Modifier::UNDERLINED;
            }
            if cell.inverse() {
                m |= Modifier::REVERSED;
            }
            style = style.add_modifier(m);
            // A wide char on the last column would spill over the border.
            if cell.is_wide() && col + 1 >= area.width {
                out.set_symbol(" ").set_style(style);
                continue;
            }
            let sym = if cell.has_contents() {
                cell.contents()
            } else {
                " "
            };
            out.set_symbol(sym).set_style(style);
        }
    }
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    if area.height == 0 {
        return;
    }
    let pal = &app.pal;
    let bg = Style::default().bg(pal.status_bg);
    let muted = Style::default().fg(pal.muted);
    let mut left = vec![];
    if app.prefix_armed {
        left.push(Span::styled(
            " PREFIX ",
            pal.selected().add_modifier(Modifier::BOLD),
        ));
    } else if app.scroll_mode {
        left.push(Span::styled(
            " SCROLL ",
            pal.selected().add_modifier(Modifier::BOLD),
        ));
    }
    let env = if app.env.is_empty() {
        "perch".to_string()
    } else {
        chat_clean(&app.env)
    };
    if app.connected() {
        left.push(Span::styled(" ● ", Style::default().fg(pal.done)));
        left.push(Span::styled(env, Style::default().fg(pal.text2)));
    } else {
        left.push(Span::styled(" ● ", Style::default().fg(pal.attention)));
        left.push(Span::styled(
            format!("{env} · reconnecting…"),
            Style::default().fg(pal.attention),
        ));
    }
    if app.prefix_armed {
        left.push(Span::styled(
            "   o agent · c new · | split · x close · m mode · i inbox · ? keys",
            muted,
        ));
    } else if let Some((msg, _, err)) = &app.flash {
        left.push(Span::styled(
            format!("   {}", chat_clean(msg)),
            Style::default().fg(if *err { pal.error } else { pal.done }),
        ));
    }
    let (working, need, done) = app.tallies();
    let mut right = vec![
        Span::styled(
            format!("{} ", if working > 0 { spinner(app) } else { "○" }),
            Style::default().fg(pal.working),
        ),
        Span::styled(format!("{working}  "), Style::default().fg(pal.text2)),
        Span::styled(
            "● ",
            Style::default().fg(if need > 0 { ring_color(app) } else { pal.muted }),
        ),
        Span::styled(
            format!("{need} need you  "),
            if need > 0 {
                Style::default()
                    .fg(pal.attention)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(pal.text2)
            },
        ),
        Span::styled("✓ ", Style::default().fg(pal.done)),
        Span::styled(format!("{done}  "), Style::default().fg(pal.text2)),
    ];
    if need > 0 {
        right.push(Span::styled(
            format!("{} u jump  ", describe(&app.cfg.prefix)),
            muted,
        ));
    }
    right.push(Span::styled(
        format!("{} ", app.clock.clone().unwrap_or_else(clock)),
        muted,
    ));

    f.render_widget(Paragraph::new(Line::from(left)).style(bg), area);
    f.render_widget(
        Paragraph::new(Line::from(right)).alignment(Alignment::Right),
        area,
    );
}

fn clock() -> String {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
    }
}

fn popup(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn frame_block<'a>(app: &App, title: &'a str) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(app.pal.accent))
        .title(Span::styled(
            format!(" {title} "),
            Style::default()
                .fg(app.pal.accent)
                .add_modifier(Modifier::BOLD),
        ))
}

fn draw_overlay(f: &mut Frame, app: &App) {
    let pal = &app.pal;
    let area = f.area();
    let key = |s: &str| {
        Span::styled(
            s.to_string(),
            Style::default().fg(pal.accent).add_modifier(Modifier::BOLD),
        )
    };
    let dim = |s: &str| Span::styled(s.to_string(), Style::default().fg(pal.muted));
    match &app.overlay {
        Overlay::None => {}
        Overlay::Help { scroll } => {
            let r = popup(area, 66, 34);
            f.render_widget(Clear, r);
            let mut lines = vec![
                Line::from(vec![
                    dim("prefix "),
                    key(&describe(&app.cfg.prefix)),
                    dim(", then:"),
                ]),
                Line::from(""),
            ];
            let mut seen = std::collections::BTreeMap::<&str, Vec<String>>::new();
            let mut order = vec![];
            for (name, specs) in &app.cfg.keys.prefix {
                let d = crate::app::Action::describe(name);
                if d == "switch to workspace" {
                    continue;
                }
                if !seen.contains_key(d) {
                    order.push(d);
                }
                seen.entry(d)
                    .or_default()
                    .extend(specs.iter().map(|s| describe(s)));
            }
            for d in order {
                let ks = seen[d].join(" ");
                lines.push(Line::from(vec![
                    key(&format!("  {ks:<18}")),
                    Span::raw(d.to_string()),
                ]));
            }
            lines.push(Line::from(vec![
                key("  1-9               "),
                Span::raw("switch to workspace"),
            ]));
            lines.push(Line::from(""));
            lines.push(Line::from(dim("without prefix:")));
            let mut direct: Vec<String> = vec![];
            for (name, specs) in &app.cfg.keys.direct {
                if name.starts_with("workspace_") {
                    continue;
                }
                direct.push(format!(
                    "  {:<18}{}",
                    specs
                        .iter()
                        .map(|s| describe(s))
                        .collect::<Vec<_>>()
                        .join(" "),
                    crate::app::Action::describe(name)
                ));
            }
            for d in direct {
                lines.push(Line::from(d));
            }
            lines.push(Line::from("  M-1..M-9          switch to workspace"));
            lines.push(Line::from(""));
            lines.push(Line::from(dim("in an agent pane:")));
            for (k, what) in [
                ("enter", "send the message"),
                ("shift+enter", "new line"),
                ("shift+tab", "next safe permission mode"),
                ("up / down", "select a tool row"),
                ("enter (row)", "expand or collapse the tool row"),
                ("pgup / pgdn", "scroll the chat"),
                ("y / a / n", "allow / always allow / deny the request"),
                ("v", "show the request's whole input"),
                ("tab", "switch between the request and writing"),
                ("ctrl+c", "clear the draft, or stop the turn"),
                ("ctrl+r", "resume a session parked at its limit"),
                ("ctrl+o", "continue on the other provider"),
            ] {
                lines.push(Line::from(vec![
                    key(&format!("  {k:<18}")),
                    Span::raw(what),
                ]));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(dim("new agent prompt (prefix o):")));
            for (k, what) in [
                ("tab", "next field: task, folder, provider, mode"),
                ("enter", "start the agent (on mode: open the picker)"),
                (
                    "ctrl+s",
                    "start a continued thread (Enter is a new line there)",
                ),
                ("esc", "close"),
            ] {
                lines.push(Line::from(vec![
                    key(&format!("  {k:<18}")),
                    Span::raw(what),
                ]));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(dim(
                "rings: amber = agent needs you, green = agent finished.",
            )));
            lines.push(Line::from(dim(
                "agents can ring a pane with `perch notify \"msg\"`.",
            )));
            lines.push(Line::from(dim(&format!(
                "keys live in {}",
                shorten_path(&crate::config::config_path())
            ))));
            let p = Paragraph::new(lines)
                .block(frame_block(app, "help"))
                .scroll((*scroll, 0));
            f.render_widget(p, r);
        }
        Overlay::Confirm(c) => {
            let text = match c {
                Confirm::ClosePane(id) => {
                    let name = app
                        .views
                        .get(id)
                        .map(|p| chat_clean(p.title()))
                        .unwrap_or_default();
                    format!("Close '{name}'? Its process is still running.")
                }
                Confirm::Quit => "Detach from perch?".to_string(),
            };
            let r = popup(area, 52, 5);
            f.render_widget(Clear, r);
            let lines = vec![
                Line::from(text),
                Line::from(vec![key("y"), dim(" yes   "), key("any key"), dim(" no")]),
            ];
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: true })
                    .block(frame_block(app, "confirm")),
                r,
            );
        }
        Overlay::Rename { buf } => {
            let r = popup(area, 44, 3);
            f.render_widget(Clear, r);
            f.render_widget(
                Paragraph::new(format!("{buf}▏"))
                    .block(frame_block(app, "rename workspace · empty = auto")),
                r,
            );
        }
        Overlay::Launcher { sel } => {
            let h = app.cfg.presets.len() as u16 + 5;
            let r = popup(area, 54, h);
            f.render_widget(Clear, r);
            let mut lines = vec![];
            for (i, p) in app.cfg.presets.iter().enumerate() {
                let cmd = if p.command.is_empty() {
                    "$SHELL".to_string()
                } else {
                    p.command.join(" ")
                };
                let hooks = if p.claude_hooks { " +hooks" } else { "" };
                let style = if i == *sel {
                    pal.selected()
                } else {
                    Style::default()
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!(" {} {:<10}", i + 1, p.name),
                        style.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" {cmd}{hooks} "),
                        if i == *sel {
                            style
                        } else {
                            Style::default().fg(pal.muted)
                        },
                    ),
                ]));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                key("enter"),
                dim(" workspace  "),
                key("|"),
                dim(" split right  "),
                key("-"),
                dim(" split down"),
            ]));
            f.render_widget(Paragraph::new(lines).block(frame_block(app, "launch")), r);
        }
        Overlay::Inbox { sel } => {
            let rings = app.rings();
            let r = popup(area, 70, (rings.len() as u16 + 5).max(6));
            f.render_widget(Clear, r);
            let mut lines = vec![];
            if rings.is_empty() {
                lines.push(Line::from(dim("Nothing needs you.")));
            }
            for (i, (wi, pid)) in rings.iter().enumerate() {
                let Some(p) = app.views.get(pid) else {
                    continue;
                };
                let Some(ring) = &p.meta.ring else { continue };
                let at = ring
                    .at
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or_default();
                let ago = app.now_ms.unwrap_or_else(now_ms).saturating_sub(at) / 1000;
                let ago = if ago < 60 {
                    format!("{ago}s")
                } else {
                    format!("{}m", ago / 60)
                };
                let c = if ring.kind == RingKind::Attention {
                    pal.attention
                } else {
                    pal.done
                };
                let style = if i == *sel {
                    pal.selected()
                } else {
                    Style::default()
                };
                lines.push(Line::from(vec![
                    Span::styled("● ", Style::default().fg(c)),
                    Span::styled(
                        format!("{:<14}", trunc(&chat_clean(&app.ws_name(*wi)), 14)),
                        style.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" {:<40}", trunc(&chat_clean(&ring.message), 40)),
                        style,
                    ),
                    Span::styled(format!(" {ago:>4}"), Style::default().fg(pal.muted)),
                ]));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                key("enter"),
                dim(" jump  "),
                key("x"),
                dim(" dismiss  "),
                key("c"),
                dim(" clear all"),
            ]));
            f.render_widget(Paragraph::new(lines).block(frame_block(app, "inbox")), r);
        }
        Overlay::Mode { target, sel } => {
            let (provider, mode) = app.mode_of(*target);
            let opts = App::mode_options(&provider);
            let r = popup(area, 80, opts.len() as u16 + 7);
            f.render_widget(Clear, r);
            // Label column, the ✓ and the borders: notes are cut, never wrapped.
            let note_w = (r.width as usize).saturating_sub(2 + 14 + 3);
            let mut lines = vec![];
            for (i, (id, label, note)) in opts.iter().enumerate() {
                if *id == BYPASS {
                    lines.push(Line::from(Span::styled(
                        "─".repeat((r.width as usize).saturating_sub(2)),
                        Style::default().fg(pal.border),
                    )));
                }
                let st = if i == *sel {
                    pal.selected()
                } else if *id == BYPASS {
                    Style::default().fg(pal.error).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(pal.text)
                };
                let mut row = vec![
                    Span::styled(
                        format!(" {:<13}", if *id == BYPASS { "⚠ Bypass" } else { label }),
                        st,
                    ),
                    Span::styled(
                        format!(" {}", trunc(note, note_w)),
                        Style::default().fg(pal.muted),
                    ),
                ];
                if *id == mode {
                    row.push(Span::styled(" ✓", Style::default().fg(pal.done)));
                }
                lines.push(Line::from(row));
            }
            let names: Vec<&str> = chat::safe_modes(&provider).iter().map(|m| m.1).collect();
            lines.push(Line::from(""));
            lines.push(Line::from(dim(&format!(
                "Shift+Tab cycles {}.{}",
                names.join(", "),
                if chat::offers_bypass(&provider) {
                    " Bypass only from here."
                } else {
                    ""
                }
            ))));
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .block(frame_block(app, "Permission mode")),
                r,
            );
        }
        Overlay::Bypass { target } => {
            let (provider, _) = app.mode_of(*target);
            let name = chat::provider_name(&provider);
            let cwd = match target {
                ModeTarget::Pane(id) => app
                    .views
                    .get(id)
                    .and_then(|p| p.meta.cwd.clone())
                    .map(|c| shorten_path(&c)),
                ModeTarget::Home => Some(app.home.folder.clone()).filter(|f| !f.is_empty()),
            };
            let r = popup(area, 66, 14);
            f.render_widget(Clear, r);
            let red = Style::default().fg(pal.error).add_modifier(Modifier::BOLD);
            let lines = vec![
                Line::from(Span::styled(format!("⚠ Turn on Bypass for {name}?"), red)),
                Line::from(""),
                Line::from(Span::styled(
                    format!(
                        "{name} will run every tool without asking: shell commands, file writes and deletes, network, git push. Nothing reaches your inbox until it stops."
                    ),
                    Style::default().fg(pal.text2),
                )),
                Line::from(""),
                Line::from(format!(
                    "• Only this thread{}",
                    cwd.map(|c| format!(", in {}", chat_clean(&c)))
                        .unwrap_or_default()
                )),
                Line::from("• A red bypass badge stays on the pane and in the sidebar"),
                Line::from("• Switch back any time from the badge, or Shift+Tab"),
                Line::from(""),
                Line::from(vec![
                    key("shift+b"),
                    Span::styled(" Turn on Bypass", red),
                    dim("    any other key cancels"),
                ]),
            ];
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(pal.error))
                .title(Span::styled(" Turn on Bypass ", red));
            f.render_widget(
                Paragraph::new(lines).wrap(Wrap { trim: true }).block(block),
                r,
            );
        }
        Overlay::Settings { sel, edit, dirty } => {
            let items = settings::flat();
            let r = popup(area, 78, 32);
            f.render_widget(Clear, r);
            let title = if *dirty {
                "settings · unsaved"
            } else {
                "settings"
            };
            let block = frame_block(app, title);
            let ir = block.inner(r);
            f.render_widget(block, r);
            // list area leaves 3 lines for help + footer
            let list_h = ir.height.saturating_sub(3) as usize;
            let mut rows: Vec<Line> = vec![];
            let mut sel_row = 0;
            let mut last_section = "";
            for (i, (section, item)) in items.iter().enumerate() {
                if *section != last_section {
                    if !rows.is_empty() {
                        rows.push(Line::from(""));
                    }
                    rows.push(Line::from(Span::styled(
                        section.to_string(),
                        Style::default().fg(pal.accent).add_modifier(Modifier::BOLD),
                    )));
                    last_section = section;
                }
                let selected = i == *sel;
                if selected {
                    sel_row = rows.len();
                }
                let value = match (selected, edit) {
                    (true, Some(buf)) => format!("{buf}▏"),
                    _ => settings::get(&app.cfg, item.key),
                };
                let value_style = match item.kind {
                    settings::Kind::Bool if value == "on" => Style::default().fg(pal.done),
                    settings::Kind::Bool => Style::default().fg(pal.muted),
                    _ if item.key.starts_with("theme.") && !value.is_empty() => {
                        Style::default().fg(crate::config::parse_color(&value))
                    }
                    _ => Style::default(),
                };
                let arrows = !matches!(item.kind, settings::Kind::Text) && selected;
                let label_style = if selected {
                    pal.selected()
                } else {
                    Style::default()
                };
                rows.push(Line::from(vec![
                    Span::styled(format!("  {:<28}", item.label), label_style),
                    Span::raw("  "),
                    Span::styled(
                        if arrows { "‹ " } else { "  " },
                        Style::default().fg(pal.muted),
                    ),
                    Span::styled(
                        trunc(&value, 38),
                        value_style.add_modifier(if selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                    ),
                    Span::styled(
                        if arrows { " ›" } else { "" },
                        Style::default().fg(pal.muted),
                    ),
                ]));
            }
            let offset = sel_row.saturating_sub(list_h.saturating_sub(2));
            let visible: Vec<Line> = rows.into_iter().skip(offset).take(list_h).collect();
            f.render_widget(
                Paragraph::new(visible),
                Rect {
                    height: list_h as u16,
                    ..ir
                },
            );
            let help = items.get(*sel).map(|(_, i)| i.help).unwrap_or("");
            f.render_widget(
                Paragraph::new(Span::styled(
                    help,
                    Style::default()
                        .fg(pal.muted)
                        .add_modifier(Modifier::ITALIC),
                ))
                .wrap(Wrap { trim: true }),
                Rect {
                    y: ir.y + list_h as u16,
                    height: 2,
                    ..ir
                },
            );
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    key("↑↓"),
                    dim(" move  "),
                    key("←→"),
                    dim(" change  "),
                    key("enter"),
                    dim(" edit  "),
                    key("s"),
                    dim(" save  "),
                    key("esc"),
                    dim(" close"),
                ])),
                Rect {
                    y: ir.y + ir.height - 1,
                    height: 1,
                    ..ir
                },
            );
        }
    }
}

#[cfg(test)]
#[path = "ui_snapshots.rs"]
mod snapshots;

#[cfg(test)]
mod tests {
    use ratatui::buffer::Cell;

    use super::*;

    fn rows(buf: &Buffer, area: Rect) -> Vec<String> {
        (area.y..area.y + area.height)
            .map(|y| {
                (area.x..area.x + area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn other_sized_pty_is_clipped_or_padded_without_stale_cells() {
        let mut parser = vt100::Parser::new(4.try_into().unwrap(), 10.try_into().unwrap(), 0);
        parser.process(b"0123456789\r\nsecond\r\nthird\r\nfourth");

        let small = Rect::new(1, 1, 5, 2);
        let mut buf = Buffer::filled(Rect::new(0, 0, 8, 4), Cell::new("X"));
        render_screen(&mut buf, small, parser.screen());
        assert_eq!(rows(&buf, small), ["01234", "secon"]);
        assert_eq!(buf[(6, 1)].symbol(), "X");

        let large = Rect::new(0, 0, 14, 6);
        let mut buf = Buffer::filled(large, Cell::new("X"));
        render_screen(&mut buf, large, parser.screen());
        assert_eq!(
            rows(&buf, large),
            [
                "0123456789    ",
                "second        ",
                "third         ",
                "fourth        ",
                "              ",
                "              ",
            ]
        );
    }
}

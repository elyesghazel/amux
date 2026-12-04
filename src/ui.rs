//! Drawing. Pure function of App state.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};

use crate::app::WsState;
use crate::app::{App, Confirm, MAX_AGENT_ROWS, Overlay};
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
    f.render_widget(Block::default().style(Style::default()), area);
    if let Some(sb) = app.sidebar_area {
        draw_sidebar(f, app, sb);
    }
    if app.workspaces.is_empty() {
        let p = Paragraph::new("no workspaces").alignment(Alignment::Center);
        f.render_widget(p, app.main_area);
    }
    for (id, rect) in &app.pane_rects {
        if let Some(p) = app.views.get(id) {
            draw_pane(f, app, p, *rect);
        }
    }
    draw_status(f, app, app.status_area);
    draw_overlay(f, app);
    draw_caption(f, app);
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

    let rings = app.rings().len();
    let mut header = vec![Span::styled(
        " perch",
        Style::default().fg(pal.accent).add_modifier(Modifier::BOLD),
    )];
    if rings > 0 {
        let need = app
            .rings()
            .first()
            .and_then(|(_, p)| app.views.get(p)?.meta.ring.as_ref())
            .is_some_and(|r| r.kind == RingKind::Attention);
        let c = if need { ring_color(app) } else { pal.done };
        header.push(Span::styled(
            format!("  ● {rings}"),
            Style::default().fg(c).add_modifier(Modifier::BOLD),
        ));
    }
    f.render_widget(
        Paragraph::new(Line::from(header)).style(bg),
        Rect {
            height: 1,
            ..content
        },
    );

    let mut y = content.y + 2;
    let bottom = content.y + content.height;
    for i in 0..app.workspaces.len() {
        let per = app.ws_block_height(i);
        if y + 1 > bottom {
            break;
        }
        let active = i == app.active;
        let state = app.ws_state(i);
        let (dot, dot_style) = match state {
            WsState::Attention => ("●", Style::default().fg(ring_color(app))),
            WsState::Done => ("●", Style::default().fg(pal.done)),
            WsState::Working => (spinner(app), Style::default().fg(pal.working)),
            WsState::Error => ("✕", Style::default().fg(pal.error)),
            WsState::Idle => ("○", Style::default().fg(pal.muted)),
        };
        let marker = if active {
            Span::styled("▌", Style::default().fg(pal.accent))
        } else {
            Span::raw(" ")
        };
        let n_panes = app.ws_panes(i).len();
        let name_style = if active {
            Style::default().add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Reset)
        };
        let count = if n_panes > 1 {
            format!(" ⧉{n_panes}")
        } else {
            String::new()
        };
        let num = format!("{:>2} ", i + 1);
        let name_w = w.saturating_sub(1 + num.len() + 2 + count.chars().count());
        let mut lines = vec![Line::from(vec![
            marker.clone(),
            Span::styled(num, Style::default().fg(pal.muted)),
            Span::styled(dot, dot_style),
            Span::raw(" "),
            Span::styled(trunc(&app.ws_name(i), name_w), name_style),
            Span::styled(count, Style::default().fg(pal.muted)),
        ])];
        let focus = app.views.get(&app.workspaces[i].focus);
        let indent = "      ";
        let sub_w = w.saturating_sub(indent.len() + 1);
        if app.cfg.sidebar.show_cwd || app.cfg.sidebar.show_branch {
            let mut parts = vec![];
            if let Some(p) = focus {
                if !p.meta.fg.is_empty() {
                    parts.push(p.meta.fg.clone());
                }
                if app.cfg.sidebar.show_branch
                    && let Some(b) = &p.meta.branch
                {
                    parts.push(format!(" {b}"));
                }
                if app.cfg.sidebar.show_cwd
                    && let Some(c) = &p.meta.cwd
                {
                    parts.push(shorten_path(c));
                }
            }
            lines.push(Line::from(vec![
                if active {
                    marker.clone()
                } else {
                    Span::raw(" ")
                },
                Span::styled(
                    format!("{}{}", &indent[1..], trunc(&parts.join(" · "), sub_w)),
                    Style::default().fg(pal.muted),
                ),
            ]));
        }
        if app.cfg.sidebar.show_message {
            let (text, style) = match app.ws_message(i) {
                Some((m, true)) => (
                    m,
                    Style::default()
                        .fg(if state == WsState::Attention {
                            ring_color(app)
                        } else {
                            pal.done
                        })
                        .add_modifier(Modifier::ITALIC),
                ),
                Some((m, false)) => (
                    m,
                    Style::default()
                        .fg(pal.muted)
                        .add_modifier(Modifier::ITALIC),
                ),
                None => ("", Style::default()),
            };
            lines.push(Line::from(vec![
                if active {
                    marker.clone()
                } else {
                    Span::raw(" ")
                },
                Span::styled(format!("{}{}", &indent[1..], trunc(text, sub_w)), style),
            ]));
        }
        let agents = app.ws_agents(i);
        let shown = agents.len().min(MAX_AGENT_ROWS);
        for (n, id) in agents.iter().take(shown).enumerate() {
            let Some(p) = app.views.get(id) else {
                continue;
            };
            let last = n + 1 == shown;
            let more = agents.len() - shown;
            let branch = if last { "└" } else { "├" };
            let (icon, ist) = agent_icon(app, p);
            let name = if last && more > 0 {
                format!("{} +{more}", p.title())
            } else {
                p.title().to_string()
            };
            let name_st = if app.workspaces[i].focus == *id && active {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Reset)
            };
            lines.push(Line::from(vec![
                if active {
                    marker.clone()
                } else {
                    Span::raw(" ")
                },
                Span::styled(format!("   {branch} "), Style::default().fg(pal.muted)),
                Span::styled(icon, ist),
                Span::raw(" "),
                Span::styled(trunc(&name, w.saturating_sub(8)), name_st),
            ]));
        }
        let h = per.min(bottom - y);
        f.render_widget(
            Paragraph::new(lines).style(bg),
            Rect {
                y,
                height: h,
                ..content
            },
        );
        y += per + 1;
    }

    if content.height > 4 {
        let hint = format!(" {} a  new agent", describe(&app.cfg.prefix));
        f.render_widget(
            Paragraph::new(Span::styled(
                trunc(&hint, w),
                Style::default().fg(pal.muted),
            ))
            .style(bg),
            Rect {
                y: bottom - 1,
                height: 1,
                ..content
            },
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
        _ if p.meta.working || p.meta.state == Working || p.meta.state == Starting => {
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
        trunc(p.title(), rect.width.saturating_sub(6) as usize / 2),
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
        right.push_str(&shorten_path(c));
    }
    if let Some(b) = &p.meta.branch {
        right.push_str(&format!("  {b}"));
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
            format!(" {} ", trunc(&r.message, rect.width as usize - 4)),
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
    let mut left = vec![];
    if app.prefix_armed {
        left.push(Span::styled(
            " PREFIX ",
            Style::default()
                .fg(Color::Black)
                .bg(pal.accent)
                .add_modifier(Modifier::BOLD),
        ));
    } else if app.scroll_mode {
        left.push(Span::styled(
            " SCROLL ",
            Style::default()
                .fg(Color::Black)
                .bg(pal.working)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        left.push(Span::styled(
            format!(" {} ", describe(&app.cfg.prefix)),
            Style::default().fg(pal.muted),
        ));
    }
    if app.ws().is_some() {
        left.push(Span::styled(
            format!(" {}/{} ", app.active + 1, app.workspaces.len()),
            Style::default().fg(pal.muted),
        ));
        left.push(Span::styled(
            app.ws_name(app.active),
            Style::default().add_modifier(Modifier::BOLD),
        ));
    }
    if app.prefix_armed {
        left.push(Span::styled(
            "   c new · a agent · | split · - split · x close · u ring · s settings · ? help",
            Style::default().fg(pal.muted),
        ));
    }

    let mut right = vec![];
    if !app.connected() {
        right.push(Span::styled(
            "● reconnecting… ",
            Style::default()
                .fg(pal.attention)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some((msg, _, err)) = &app.flash {
        right.push(Span::styled(
            format!("{msg} "),
            Style::default().fg(if *err { pal.error } else { pal.done }),
        ));
    } else {
        let rings = app.rings();
        let need = rings
            .iter()
            .filter(|(_, p)| {
                app.views
                    .get(p)
                    .and_then(|p| p.meta.ring.as_ref())
                    .is_some_and(|r| r.kind == RingKind::Attention)
            })
            .count();
        let done = rings.len() - need;
        if need > 0 {
            right.push(Span::styled(
                format!("● {need} need you "),
                Style::default().fg(pal.attention),
            ));
        }
        if done > 0 {
            right.push(Span::styled(
                format!("● {done} done "),
                Style::default().fg(pal.done),
            ));
        }
        if !rings.is_empty() {
            right.push(Span::styled(
                format!("· {} u jump   ", describe(&app.cfg.prefix)),
                Style::default().fg(pal.muted),
            ));
        }
        right.push(Span::styled(
            format!("{} ? help ", describe(&app.cfg.prefix)),
            Style::default().fg(pal.muted),
        ));
    }
    right.push(Span::styled(
        format!(" {} ", clock()),
        Style::default().fg(pal.muted),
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
            lines.push(Line::from(dim(
                "rings: blue = agent needs you, green = agent finished.",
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
                    let name = app.views.get(id).map(|p| p.title()).unwrap_or_default();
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
                    Style::default().fg(Color::Black).bg(pal.accent)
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
                lines.push(Line::from(dim("nothing needs you")));
            }
            for (i, (wi, pid)) in rings.iter().enumerate() {
                let Some(p) = app.views.get(pid) else {
                    continue;
                };
                let Some(ring) = &p.meta.ring else { continue };
                let ago = ring.at.elapsed().unwrap_or_default().as_secs();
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
                    Style::default().bg(pal.border)
                } else {
                    Style::default()
                };
                lines.push(Line::from(vec![
                    Span::styled("● ", Style::default().fg(c)),
                    Span::styled(
                        format!("{:<14}", trunc(&app.ws_name(*wi), 14)),
                        style.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" {:<40}", trunc(&ring.message, 40)), style),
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
            f.render_widget(Paragraph::new(lines).block(frame_block(app, "rings")), r);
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
                    Style::default().fg(Color::Black).bg(pal.accent)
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

//! Drawing the left column (#98) and a watcher's detail.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::{agent_icon, chat_clean, frame_block, popup, ring_color, spinner, trunc};
use crate::app::{App, SideRow, Watch, WatchState, WsState};
use crate::chat::BYPASS;
use crate::config::shorten_path;

pub(super) fn draw_sidebar(f: &mut Frame, app: &App, area: Rect) {
    let pal = &app.pal;
    let bg = Style::default().bg(pal.sidebar_bg);
    f.render_widget(Clear, area);
    f.render_widget(Block::default().style(bg), area);
    // One hairline towards the panes, which also reads without surface colour.
    let left = app.cfg.sidebar.position != "right";
    let sep_x = if left {
        area.right().saturating_sub(1)
    } else {
        area.x
    };
    let buf = f.buffer_mut();
    for y in area.y..area.bottom() {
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
    let put = |f: &mut Frame, y: u16, line: Line, style: Style| {
        if y < content.bottom() {
            f.render_widget(
                Paragraph::new(line).style(style),
                Rect {
                    y,
                    height: 1,
                    ..content
                },
            );
        }
    };
    put(
        f,
        content.y,
        split_line(
            vec![
                Span::styled(" ◯ ", Style::default().fg(pal.text)),
                Span::styled(
                    "perch",
                    Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
                ),
            ],
            vec![Span::styled("^K search ", muted)],
            w,
        ),
        bg,
    );
    let layout = app.side_layout(area);
    for (y, row, selected) in &layout.rows {
        let line = row_line(app, row, w);
        if *selected {
            // The selection paints the whole row, over the state colours'
            // own backgrounds too.
            put(f, *y, line, bg);
            let style = pal.selected();
            let buf = f.buffer_mut();
            for x in content.x..content.right() {
                if let Some(c) = buf.cell_mut((x, *y)) {
                    if let Some(b) = style.bg {
                        c.set_bg(b);
                    }
                    c.modifier |= style.add_modifier;
                }
            }
        } else {
            put(f, *y, line, bg);
        }
    }
    if let Some(y) = layout.footer {
        let env = if app.env.is_empty() {
            "perch".to_string()
        } else {
            chat_clean(&app.env)
        };
        let (dot, state) = if app.connected() {
            (pal.done, "connected")
        } else {
            (pal.attention, "reconnecting…")
        };
        let room = w.saturating_sub(state.width() + 5);
        put(
            f,
            y,
            split_line(
                vec![
                    Span::styled(" ● ", Style::default().fg(dot)),
                    Span::styled(trunc(&env, room), Style::default().fg(pal.text2)),
                ],
                vec![Span::styled(format!("{state} "), muted)],
                w,
            ),
            bg,
        );
    }
}

/// `left` and `right` on one line of width `w`; `right` goes first when
/// there is no room.
fn split_line<'a>(mut left: Vec<Span<'a>>, right: Vec<Span<'a>>, w: usize) -> Line<'a> {
    let used: usize = left.iter().map(Span::width).sum();
    let tail: usize = right.iter().map(Span::width).sum();
    if used + tail < w {
        left.push(Span::raw(" ".repeat(w - used - tail)));
        left.extend(right);
    }
    Line::from(left)
}

/// Which of a row's name and note is cut first when both don't fit.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Keep {
    Name,
    Note,
}

/// A name with a note at the right edge.
fn named<'a>(
    mut lead: Vec<Span<'a>>,
    name: String,
    name_style: Style,
    note: String,
    note_style: Style,
    keep: Keep,
    w: usize,
) -> Line<'a> {
    let used: usize = lead.iter().map(Span::width).sum();
    let room = w.saturating_sub(used + 1);
    let note = if note.is_empty() || name.width() + note.width() + 2 <= room {
        note
    } else {
        let name_part = match keep {
            Keep::Name => name.width().min(room * 3 / 5),
            // The name keeps enough to be told apart.
            Keep::Note => name.width().min(8),
        };
        trunc(&note, room.saturating_sub(name_part + 2))
    };
    let name_w = room.saturating_sub(if note.is_empty() { 0 } else { note.width() + 1 });
    lead.push(Span::styled(trunc(&name, name_w), name_style));
    if note.is_empty() {
        return Line::from(lead);
    }
    split_line(lead, vec![Span::styled(format!("{note} "), note_style)], w)
}

fn row_line<'a>(app: &App, row: &SideRow, w: usize) -> Line<'a> {
    let pal = &app.pal;
    let muted = Style::default().fg(pal.muted);
    let plain = Style::default().fg(pal.text2);
    let strong = Style::default().fg(pal.text).add_modifier(Modifier::BOLD);
    let warn = Span::styled(
        " ⚠",
        Style::default().fg(pal.error).add_modifier(Modifier::BOLD),
    );
    match row {
        SideRow::NewTask => split_line(
            vec![Span::styled(
                " + New task",
                if app.home_open() { strong } else { plain },
            )],
            vec![Span::styled(
                format!("{} o ", crate::keys::describe(&app.cfg.prefix)),
                muted,
            )],
            w,
        ),
        SideRow::Group(label) => {
            let st = if label == "Needs you" && app.tallies().1 > 0 {
                Style::default()
                    .fg(pal.attention)
                    .add_modifier(Modifier::BOLD)
            } else {
                muted.add_modifier(Modifier::BOLD)
            };
            Line::from(Span::styled(format!(" {label}"), st))
        }
        SideRow::Note(text) => Line::from(Span::styled(
            format!("   {}", trunc(text, w.saturating_sub(4))),
            muted,
        )),
        SideRow::Project(label) => Line::from(vec![
            Span::styled(" ▾ ", muted),
            Span::styled(trunc(label, w.saturating_sub(4)), plain),
        ]),
        SideRow::Gap => Line::default(),
        SideRow::Message(i) => {
            let (m, ring) = app.ws_message(*i).unwrap_or(("", false));
            let st = match app.ws_state(*i) {
                WsState::Attention if ring => Style::default().fg(pal.attention),
                WsState::Done if ring => Style::default().fg(pal.done),
                _ => muted,
            };
            Line::from(Span::styled(
                format!("     {}", trunc(&chat_clean(m), w.saturating_sub(6))),
                st.add_modifier(Modifier::ITALIC),
            ))
        }
        SideRow::Ws(i) => {
            let i = *i;
            let active = i == app.active && !app.home_open();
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
                .map(|b| chat_clean(&b))
                .unwrap_or_default();
            let mut line = named(
                vec![
                    if active {
                        Span::styled("▌", Style::default().fg(pal.accent))
                    } else {
                        Span::raw(" ")
                    },
                    Span::raw("  "),
                    Span::styled(dot, dot_style),
                    Span::raw(" "),
                ],
                chat_clean(&app.ws_name(i)),
                if active { strong } else { plain },
                if bypass { String::new() } else { branch },
                muted,
                Keep::Name,
                w.saturating_sub(if bypass { 2 } else { 0 }),
            );
            if bypass {
                line.spans.push(warn);
            }
            line
        }
        SideRow::Pane { ws, id, depth } => {
            let Some(p) = app.views.get(id) else {
                return Line::default();
            };
            let (icon, ist) = agent_icon(app, p);
            let focused = !app.home_open()
                && *ws == app.active
                && app.workspaces.get(*ws).is_some_and(|w| w.focus == *id);
            let depth = *depth;
            let indent = "  ".repeat(depth.min(4));
            let lead = if depth > 1 { "↳ " } else { "" };
            let bypass = p
                .meta
                .agent
                .as_ref()
                .is_some_and(|a| a.permission_mode == BYPASS);
            let mut line = named(
                vec![
                    Span::raw(format!(" {indent}")),
                    Span::styled(lead, muted),
                    Span::styled(icon, ist),
                    Span::raw(" "),
                ],
                chat_clean(p.title()),
                if focused { strong } else { plain },
                String::new(),
                muted,
                Keep::Name,
                w.saturating_sub(if bypass { 2 } else { 0 }),
            );
            if bypass {
                line.spans.push(warn);
            }
            line
        }
        SideRow::Room { thread, handles } => {
            let Some(p) = app.views.get(thread) else {
                return Line::default();
            };
            let (icon, ist) = agent_icon(app, p);
            named(
                vec![Span::raw("   "), Span::styled(icon, ist), Span::raw(" ")],
                chat_clean(p.title()),
                plain,
                handles.clone(),
                muted,
                Keep::Name,
                w,
            )
        }
        SideRow::Watch(watch) => {
            let (state, meta) = app.watch_state(*watch);
            let (dot, st) = watch_dot(app, state);
            named(
                vec![Span::raw(" "), Span::styled(dot, st), Span::raw(" ")],
                app.watch_name(*watch),
                if state == WatchState::Off {
                    muted
                } else {
                    plain
                },
                meta,
                match state {
                    WatchState::Waits => Style::default().fg(pal.attention),
                    WatchState::Failed => Style::default().fg(pal.error),
                    _ => muted,
                },
                Keep::Note,
                w,
            )
        }
    }
}

fn watch_dot(app: &App, state: WatchState) -> (&'static str, Style) {
    let pal = &app.pal;
    let muted = Style::default().fg(pal.muted);
    match state {
        WatchState::Waits => ("●", Style::default().fg(pal.attention)),
        WatchState::Working => (spinner(app), Style::default().fg(pal.working)),
        WatchState::Ok => ("✓", Style::default().fg(pal.done)),
        WatchState::Failed => ("✕", Style::default().fg(pal.error)),
        WatchState::Idle => ("○", muted),
        WatchState::Off => ("◌", muted),
    }
}

/// A watcher's or schedule's detail: what it is, how it stands, and its
/// newest items or runs. Every string in it is untrusted.
pub(super) fn draw_watch(f: &mut Frame, app: &App, watch: Watch, sel: usize) {
    use crate::proto::WatcherSource;
    let pal = &app.pal;
    let muted = Style::default().fg(pal.muted);
    let plain = Style::default().fg(pal.text2);
    let area = f.area();
    let r = popup(area, 84, 24);
    f.render_widget(Clear, r);
    let width = r.width.saturating_sub(4) as usize;
    let (state, meta) = app.watch_state(watch);
    let (dot, st) = watch_dot(app, state);
    let mut head: Vec<Line> = vec![Line::from(vec![
        Span::styled(format!(" {dot} "), st),
        Span::styled(meta, plain),
    ])];
    let field = |label: &str, value: String| {
        Line::from(vec![
            Span::styled(format!(" {label:<9}"), muted),
            Span::styled(trunc(&value, width.saturating_sub(10)), plain),
        ])
    };
    // (status, title, can be opened)
    let mut rows: Vec<(String, String, bool)> = vec![];
    let panes = app.watch_panes(watch);
    let (title, list) = match watch {
        Watch::Watcher(id) => {
            if let Some(w) = app.watcher(id) {
                let source = match &w.spec.source {
                    WatcherSource::GithubIssues { repo } => format!("GitHub issues of {repo}"),
                    other => serde_json::to_value(other)
                        .ok()
                        .and_then(|v| {
                            let kind = v["type"].as_str()?.replace('_', " ");
                            Some(match v["repo"].as_str() {
                                Some(repo) => format!("{kind} of {repo}"),
                                None => kind,
                            })
                        })
                        .unwrap_or_default(),
                };
                head.push(field("source", chat_clean(&source)));
                head.push(field("agent", chat_clean(&w.spec.action.preset)));
                head.push(field(
                    "folder",
                    chat_clean(&shorten_path(&w.spec.action.cwd)),
                ));
                if let Some(t) = w.last_poll {
                    head.push(field("checked", app.when(t)));
                }
                if let Some(e) = &w.error {
                    head.push(Line::from(Span::styled(
                        format!(" {}", trunc(&chat_clean(e), width)),
                        Style::default().fg(pal.error),
                    )));
                }
                rows = w
                    .items
                    .iter()
                    .zip(&panes)
                    .map(|(i, p)| (status_word(&i.status), chat_clean(&i.title), p.is_some()))
                    .collect();
            }
            ("watcher", "items")
        }
        Watch::Schedule(id) => {
            if let Some(s) = app.schedule(id) {
                head.push(field("cron", chat_clean(&s.spec.cron)));
                head.push(field("agent", chat_clean(&s.spec.preset)));
                head.push(field("folder", chat_clean(&shorten_path(&s.spec.cwd))));
                if let Some(t) = s.next_run {
                    head.push(field("next", app.when(t)));
                }
                head.push(field(
                    "prompt",
                    chat_clean(s.spec.prompt.lines().next().unwrap_or("")),
                ));
                rows = s
                    .runs
                    .iter()
                    .zip(&panes)
                    .map(|(run, p)| {
                        let what = run
                            .summary
                            .as_deref()
                            .or(run.reason.as_deref())
                            .and_then(|t| t.lines().next())
                            .map(chat_clean)
                            .unwrap_or_default();
                        (
                            status_word(&run.status),
                            format!("{}  {what}", app.when(run.started_ms)),
                            p.is_some(),
                        )
                    })
                    .collect();
            }
            ("schedule", "runs")
        }
    };
    head.push(Line::default());
    head.push(Line::from(Span::styled(
        format!(" Recent {list}"),
        muted.add_modifier(Modifier::BOLD),
    )));
    if rows.is_empty() {
        head.push(Line::from(Span::styled(" none yet", muted)));
    }
    let space = (r.height as usize).saturating_sub(head.len() + 4);
    let from = (sel + 1).saturating_sub(space);
    let mut lines = head;
    for (i, (status, what, open)) in rows.into_iter().enumerate().skip(from).take(space) {
        let line = Line::from(vec![
            Span::styled(format!(" {status:<11}"), muted),
            Span::styled(trunc(&what, width.saturating_sub(15)), plain),
            Span::styled(if open { " ↵" } else { "" }, muted),
        ]);
        lines.push(if i == sel {
            line.patch_style(pal.selected())
        } else {
            line
        });
    }
    while lines.len() + 3 < r.height as usize {
        lines.push(Line::default());
    }
    let key = |k: &str| Span::styled(k.to_string(), Style::default().fg(pal.accent));
    lines.push(Line::from(vec![
        key(" ↑↓"),
        Span::styled(" choose  ", muted),
        key("enter"),
        Span::styled(" open its pane  ", muted),
        key("esc"),
        Span::styled(" close  ", muted),
        Span::styled("approve and edit in the web client", muted),
    ]));
    let title = format!("{title} · {}", trunc(&app.watch_name(watch), width));
    f.render_widget(Paragraph::new(lines).block(frame_block(app, &title)), r);
}

/// An item or run status as a short word.
fn status_word<T: serde::Serialize>(status: &T) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|v| v.as_str().map(|s| s.replace('_', " ")))
        .unwrap_or_default()
}

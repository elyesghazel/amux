//! The command palette and the composer's completion popup (#98).

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::trunc;
use crate::app::App;
use crate::layout::PaneId;

/// One list row: `label` on the left, `detail` after it or at the right edge.
fn row(app: &App, label: &str, detail: &str, right: bool, on: bool, width: usize) -> Line<'static> {
    let pal = &app.pal;
    let label = trunc(label, width.saturating_sub(2));
    let used = label.width() + 1;
    let room = width.saturating_sub(used + 3);
    let detail = if room < 4 {
        String::new()
    } else {
        trunc(detail, room)
    };
    let gap = if right {
        width.saturating_sub(used + detail.width() + 1)
    } else {
        2
    };
    let line = Line::from(vec![
        Span::raw(" "),
        Span::styled(label, Style::default().fg(pal.text)),
        Span::raw(" ".repeat(gap)),
        Span::styled(detail.clone(), Style::default().fg(pal.muted)),
        Span::raw(" ".repeat(width.saturating_sub(used + gap + detail.width()))),
    ]);
    if on { line.style(pal.selected()) } else { line }
}

pub(super) fn draw_palette(
    f: &mut Frame,
    app: &App,
    area: Rect,
    query: &str,
    sel: usize,
    picked: Option<crate::app::palette::Pick>,
) {
    let pal = &app.pal;
    let items = app.palette_items(query);
    let sel = crate::app::palette::selected(&items, sel, picked);
    let w = area.width.saturating_sub(4).min(72);
    let h = area.height.saturating_sub(4).min(20);
    if w < 20 || h < 6 {
        return;
    }
    let r = Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 4,
        width: w,
        height: h,
    };
    f.render_widget(Clear, r);
    let block = super::frame_block(app, "go to");
    let inner = block.inner(r);
    f.render_widget(block, r);
    let width = inner.width as usize;
    let muted = Style::default().fg(pal.muted);
    let typed = if query.is_empty() {
        Span::styled(
            trunc(
                "Type to search. > commands, @ agents",
                width.saturating_sub(3),
            ),
            muted,
        )
    } else {
        Span::styled(
            trunc(query, width.saturating_sub(3)),
            Style::default().fg(pal.text).add_modifier(Modifier::BOLD),
        )
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled(" › ", Style::default().fg(pal.accent)),
            typed,
        ]),
        Line::from(""),
    ];
    let shown = (inner.height as usize).saturating_sub(2);
    let first = (sel + 1).saturating_sub(shown);
    if items.is_empty() {
        lines.push(Line::from(Span::styled(" Nothing matches.", muted)));
    }
    for (i, item) in items.iter().enumerate().skip(first).take(shown) {
        let label = format!("{:<9} {}", item.group, item.label);
        lines.push(row(app, &label, &item.hint, true, i == sel, width));
    }
    f.render_widget(Paragraph::new(lines), inner);
    if matches!(app.overlay, crate::app::Overlay::Palette { .. }) && query.width() + 3 < width {
        f.set_cursor_position((inner.x + 3 + query.width() as u16, inner.y));
    }
}

/// The popup above the input of agent pane `pane`, ending at row `bottom`.
pub(super) fn draw_completions(f: &mut Frame, app: &App, pane: PaneId, column: Rect, bottom: u16) {
    let items = app.completions(pane);
    let room = bottom.saturating_sub(column.y);
    let h = (items.len() as u16).min(room);
    if h == 0 {
        return;
    }
    let sel = app.completion_sel(items.len());
    let r = Rect {
        y: bottom - h,
        height: h,
        ..column
    };
    f.render_widget(Clear, r);
    let first = (sel + 1).saturating_sub(h as usize);
    let lines: Vec<Line> = items
        .iter()
        .enumerate()
        .skip(first)
        .take(h as usize)
        .map(|(i, c)| row(app, &c.label, &c.detail, false, i == sel, r.width as usize))
        .collect();
    f.render_widget(
        Paragraph::new(lines).style(Style::default().bg(app.pal.raised)),
        r,
    );
}

//! Agent markdown as terminal lines: headings, lists, quotes, fenced code
//! with light highlighting, inline code, bold, italics, links and tables.
//! The text is the agent's and untrusted: every string goes through
//! `clean` first, so no control character or escape reaches the terminal.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::theme::Palette;

/// One line of agent text with control and invisible characters shown as
/// `<U+XXXX>` (like the web's `visible`) and tabs as spaces.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\r' => {}
            c => out.push_str(&crate::server::visible(c.encode_utf8(&mut [0; 4]))),
        }
    }
    out
}

/// Every line of `s`, cleaned.
pub fn clean_lines(s: &str) -> Vec<String> {
    s.split('\n').map(clean).collect()
}

/// Word-wraps styled spans to `width` cells. Continuation lines start with
/// `rest` (a hanging indent); the first with `first`.
pub fn wrap(
    spans: Vec<Span<'static>>,
    width: usize,
    first: Vec<Span<'static>>,
    rest: Vec<Span<'static>>,
) -> Vec<Line<'static>> {
    let width = width.max(4);
    let indent_w = |v: &Vec<Span>| v.iter().map(|s| s.width()).sum::<usize>();
    let mut lines = vec![];
    let mut cur: Vec<Span<'static>> = first.clone();
    let mut used = indent_w(&first);
    let rest_w = indent_w(&rest).min(width / 2);
    let mut at_start = true;
    // Tokens: runs of spaces or of other characters, each with its style.
    let mut tokens: Vec<(String, Style)> = vec![];
    for s in spans {
        let mut tok = String::new();
        let mut space = None;
        for c in s.content.chars() {
            let is = c == ' ';
            if space.is_some_and(|sp| sp != is) {
                tokens.push((std::mem::take(&mut tok), s.style));
            }
            space = Some(is);
            tok.push(c);
        }
        if !tok.is_empty() {
            tokens.push((tok, s.style));
        }
    }
    let flush = |lines: &mut Vec<Line<'static>>, cur: &mut Vec<Span<'static>>| {
        // A line break eats the spaces before it.
        while cur
            .last()
            .is_some_and(|s| s.content.trim().is_empty() && !s.content.is_empty())
        {
            cur.pop();
        }
        lines.push(Line::from(std::mem::take(cur)));
    };
    for (tok, style) in tokens {
        let tw = tok.width();
        let blank = tok.starts_with(' ');
        if used + tw > width && !at_start {
            if blank {
                continue;
            }
            flush(&mut lines, &mut cur);
            cur = rest.clone();
            used = rest_w;
        }
        if blank && at_start && !lines.is_empty() {
            continue;
        }
        if used + tw <= width {
            used += tw;
            cur.push(Span::styled(tok, style));
            at_start = false;
            continue;
        }
        // Longer than a line: split it by characters.
        let mut piece = String::new();
        for c in tok.chars() {
            let cw = c.width().unwrap_or(0);
            if used + cw > width && used > rest_w {
                cur.push(Span::styled(std::mem::take(&mut piece), style));
                flush(&mut lines, &mut cur);
                cur = rest.clone();
                used = rest_w;
            }
            piece.push(c);
            used += cw;
        }
        if !piece.is_empty() {
            cur.push(Span::styled(piece, style));
        }
        at_start = false;
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(Line::from(cur));
    }
    lines
}

/// Inline markdown of one (cleaned) line: `code`, **bold**, *italic*, [text](url).
pub fn inline(s: &str, base: Style, pal: &Palette) -> Vec<Span<'static>> {
    let code = Style::default()
        .fg(pal.accent)
        .bg(pal.raised)
        .add_modifier(Modifier::empty());
    let mut out = vec![];
    let mut text = String::new();
    let mut bold = false;
    let mut italic = false;
    let style = |b: bool, i: bool| {
        let mut st = base;
        if b {
            st = st.add_modifier(Modifier::BOLD);
        }
        if i {
            st = st.add_modifier(Modifier::ITALIC);
        }
        st
    };
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '`'
            && let Some(end) = chars[i + 1..].iter().position(|&d| d == '`')
        {
            if !text.is_empty() {
                out.push(Span::styled(std::mem::take(&mut text), style(bold, italic)));
            }
            let inner: String = chars[i + 1..i + 1 + end].iter().collect();
            out.push(Span::styled(inner, code));
            i += end + 2;
            continue;
        }
        if c == '*' && chars.get(i + 1) == Some(&'*') {
            out.push(Span::styled(std::mem::take(&mut text), style(bold, italic)));
            bold = !bold;
            i += 2;
            continue;
        }
        if (c == '*' || c == '_')
            && (italic || chars.get(i + 1).is_some_and(|n| !n.is_whitespace()))
            && (c == '*' || i == 0 || !chars[i - 1].is_alphanumeric())
        {
            out.push(Span::styled(std::mem::take(&mut text), style(bold, italic)));
            italic = !italic;
            i += 1;
            continue;
        }
        if c == '['
            && let Some(close) = chars[i..].iter().position(|&d| d == ']')
            && chars.get(i + close + 1) == Some(&'(')
            && let Some(end) = chars[i + close + 1..].iter().position(|&d| d == ')')
        {
            out.push(Span::styled(std::mem::take(&mut text), style(bold, italic)));
            let label: String = chars[i + 1..i + close].iter().collect();
            let url: String = chars[i + close + 2..i + close + 1 + end].iter().collect();
            out.push(Span::styled(
                label,
                style(bold, italic).add_modifier(Modifier::UNDERLINED),
            ));
            out.push(Span::styled(
                format!(" ({url})"),
                Style::default().fg(pal.muted),
            ));
            i += close + end + 2;
            continue;
        }
        text.push(c);
        i += 1;
    }
    if !text.is_empty() {
        out.push(Span::styled(text, style(bold, italic)));
    }
    out.retain(|s| !s.content.is_empty());
    out
}

const KEYWORDS: &[&str] = &[
    "fn",
    "let",
    "mut",
    "pub",
    "use",
    "mod",
    "impl",
    "struct",
    "enum",
    "match",
    "if",
    "else",
    "for",
    "while",
    "loop",
    "return",
    "const",
    "static",
    "async",
    "await",
    "def",
    "class",
    "import",
    "from",
    "function",
    "var",
    "export",
    "type",
    "interface",
    "true",
    "false",
    "null",
    "None",
    "Some",
    "self",
    "Self",
    "in",
    "of",
    "new",
    "trait",
    "where",
    "echo",
    "then",
    "fi",
    "do",
    "done",
];

/// One code line with keywords, strings, numbers and comments coloured.
fn highlight(line: &str, pal: &Palette) -> Vec<Span<'static>> {
    let base = Style::default().fg(pal.text);
    let kw = Style::default().fg(pal.accent);
    let st = Style::default().fg(pal.done);
    let com = Style::default()
        .fg(pal.muted)
        .add_modifier(Modifier::ITALIC);
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('#') || trimmed.starts_with("--") {
        return vec![Span::styled(line.to_string(), com)];
    }
    let mut out = vec![];
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '\'' {
            let end = chars[i + 1..]
                .iter()
                .position(|&d| d == c)
                .map_or(chars.len(), |e| i + e + 2);
            out.push(Span::styled(chars[i..end].iter().collect::<String>(), st));
            i = end;
        } else if c.is_alphanumeric() || c == '_' {
            let end = chars[i..]
                .iter()
                .position(|d| !(d.is_alphanumeric() || *d == '_'))
                .map_or(chars.len(), |e| i + e);
            let word: String = chars[i..end].iter().collect();
            let style = if KEYWORDS.contains(&word.as_str()) {
                kw
            } else if word.chars().all(|d| d.is_ascii_digit()) {
                st
            } else {
                base
            };
            out.push(Span::styled(word, style));
            i = end;
        } else {
            out.push(Span::styled(c.to_string(), base));
            i += 1;
        }
    }
    out
}

fn table_row(line: &str) -> Option<Vec<String>> {
    let t = line.trim();
    if !t.starts_with('|') {
        return None;
    }
    let inner = t.trim_start_matches('|').trim_end_matches('|');
    Some(inner.split('|').map(|c| c.trim().to_string()).collect())
}

fn is_rule(cells: &[String]) -> bool {
    cells
        .iter()
        .all(|c| !c.is_empty() && c.chars().all(|d| matches!(d, '-' | ':' | ' ')))
}

fn pad(s: &str, w: usize) -> String {
    let mut out: String = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if used + cw > w {
            break;
        }
        used += cw;
        out.push(c);
    }
    out + &" ".repeat(w - used)
}

/// Renders markdown `text` at `width`, with `base` as the paragraph style.
pub fn render(text: &str, width: usize, base: Style, pal: &Palette) -> Vec<Line<'static>> {
    let lines = clean_lines(text);
    let mut out: Vec<Line<'static>> = vec![];
    let mut i = 0;
    let code_bg = Style::default().bg(pal.inset);
    while i < lines.len() {
        let line = &lines[i];
        let t = line.trim_start();
        // Fenced code.
        if let Some(lang) = t.strip_prefix("```") {
            let lang = lang.trim().to_string();
            i += 1;
            if !lang.is_empty() {
                out.push(Line::from(Span::styled(
                    format!(" {lang}"),
                    Style::default().fg(pal.muted),
                )));
            }
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                let mut spans = vec![Span::styled(" ", code_bg)];
                spans.extend(highlight(&lines[i], pal).into_iter().map(|s| {
                    let st = s.style.patch(code_bg);
                    s.style(st)
                }));
                for l in wrap(spans, width, vec![], vec![Span::styled(" ", code_bg)]) {
                    out.push(l.style(code_bg));
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        // Tables: a header row, a rule, then rows.
        if let Some(head) = table_row(line)
            && let Some(rule) = lines.get(i + 1).and_then(|l| table_row(l))
            && is_rule(&rule)
        {
            let mut rows = vec![head];
            i += 2;
            while let Some(r) = lines.get(i).and_then(|l| table_row(l)) {
                rows.push(r);
                i += 1;
            }
            let cols = rows.iter().map(Vec::len).max().unwrap_or(1);
            let mut widths = vec![1usize; cols];
            for r in &rows {
                for (c, cell) in r.iter().enumerate() {
                    widths[c] = widths[c].max(cell.width());
                }
            }
            // Shrink the widest columns until the table fits.
            let total = |w: &Vec<usize>| w.iter().sum::<usize>() + 3 * cols + 1;
            while total(&widths) > width && widths.iter().any(|&w| w > 3) {
                let m = (0..cols).max_by_key(|&c| widths[c]).unwrap();
                widths[m] -= 1;
            }
            let border = Style::default().fg(pal.border);
            for (n, r) in rows.iter().enumerate() {
                let mut spans = vec![Span::styled("│", border)];
                for (c, w) in widths.iter().enumerate() {
                    let cell = r.get(c).map(String::as_str).unwrap_or("");
                    let st = if n == 0 {
                        base.add_modifier(Modifier::BOLD)
                    } else {
                        base
                    };
                    spans.push(Span::styled(format!(" {} ", pad(cell, *w)), st));
                    spans.push(Span::styled("│", border));
                }
                out.push(Line::from(spans));
                if n == 0 {
                    let rule: Vec<String> = widths.iter().map(|w| "─".repeat(w + 2)).collect();
                    out.push(Line::from(Span::styled(
                        format!("├{}┤", rule.join("┼")),
                        border,
                    )));
                }
            }
            continue;
        }
        i += 1;
        if t.is_empty() {
            if out.last().is_some_and(|l| l.width() > 0) {
                out.push(Line::default());
            }
            continue;
        }
        let hashes = t.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
            let st = if hashes == 1 {
                base.fg(pal.accent).add_modifier(Modifier::BOLD)
            } else {
                base.add_modifier(Modifier::BOLD)
            };
            out.extend(wrap(
                inline(t[hashes..].trim(), st, pal),
                width,
                vec![],
                vec![],
            ));
            continue;
        }
        if let Some(q) = t.strip_prefix('>') {
            let bar = vec![Span::styled("│ ", Style::default().fg(pal.border))];
            let st = base.fg(pal.text2).add_modifier(Modifier::ITALIC);
            out.extend(wrap(
                inline(q.trim_start(), st, pal),
                width,
                bar.clone(),
                bar,
            ));
            continue;
        }
        let indent = line.len() - t.len();
        let lead = " ".repeat(indent.min(8));
        let bullet = ["- ", "* ", "+ "].iter().find(|b| t.starts_with(**b));
        if let Some(b) = bullet {
            let first = vec![
                Span::raw(lead.clone()),
                Span::styled("• ", Style::default().fg(pal.muted)),
            ];
            let rest = vec![Span::raw(format!("{lead}  "))];
            out.extend(wrap(inline(&t[b.len()..], base, pal), width, first, rest));
            continue;
        }
        let digits = t.chars().take_while(char::is_ascii_digit).count();
        if digits > 0 && t[digits..].starts_with(". ") {
            let num = &t[..digits + 1];
            let first = vec![
                Span::raw(lead.clone()),
                Span::styled(format!("{num} "), Style::default().fg(pal.muted)),
            ];
            let rest = vec![Span::raw(format!("{lead}{}", " ".repeat(num.len() + 1)))];
            out.extend(wrap(
                inline(&t[digits + 2..], base, pal),
                width,
                first,
                rest,
            ));
            continue;
        }
        if t.chars().all(|c| c == '-' || c == '*' || c == '_') && t.len() >= 3 {
            out.push(Line::from(Span::styled(
                "─".repeat(width.min(40)),
                Style::default().fg(pal.border),
            )));
            continue;
        }
        out.extend(wrap(inline(line, base, pal), width, vec![], vec![]));
    }
    while out.last().is_some_and(|l| l.width() == 0) {
        out.pop();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Theme;
    use crate::theme::Depth;

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn renders_blocks_and_never_passes_escapes() {
        let pal = Palette::with_depth(&Theme::default(), Depth::True);
        let md = "# Title\n\nSome **bold** and `code`.\n\n- one\n- two\n\n```rust\nfn main() {}\n```\n\n| a | bb |\n|---|---|\n| 1 | 2 |\n\x1b[31mred\x1b]0;x\x07";
        let lines = render(md, 40, Style::default(), &pal);
        let t = text(&lines);
        assert_eq!(t[0], "Title");
        assert_eq!(t[2], "Some bold and code.");
        assert_eq!(t[4], "• one");
        assert!(t.contains(&" rust".to_string()), "{t:?}");
        assert!(t.contains(&" fn main() {}".to_string()), "{t:?}");
        assert!(t.contains(&"│ a │ bb │".to_string()), "{t:?}");
        assert!(t.contains(&"├───┼────┤".to_string()), "{t:?}");
        let last = t.last().unwrap();
        assert_eq!(last, "<U+001B>[31mred<U+001B>]0;x<U+0007>");
        assert!(t.iter().all(|l| !l.chars().any(|c| c.is_control())));
    }

    #[test]
    fn wraps_with_a_hanging_indent() {
        let lines = wrap(
            vec![Span::raw("alpha beta gamma delta")],
            12,
            vec![Span::raw("• ")],
            vec![Span::raw("  ")],
        );
        assert_eq!(text(&lines), ["• alpha beta", "  gamma", "  delta"]);
        let long = wrap(vec![Span::raw("abcdefghijklmnop")], 6, vec![], vec![]);
        assert_eq!(text(&long), ["abcdef", "ghijkl", "mnop"]);
    }
}

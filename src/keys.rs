//! Key specs ("ctrl+b", "alt+left", "|") and encoding keys into the bytes a
//! program in a PTY expects.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeySpec {
    pub code: KeyCode,
    pub mods: KeyModifiers,
}

pub fn parse_spec(s: &str) -> Option<KeySpec> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    // A lone "+" or "-" is the key itself, not a separator.
    let (mod_part, key_part) = if s.len() > 1 {
        match s.rfind('+') {
            Some(i) if i + 1 < s.len() => (&s[..i], &s[i + 1..]),
            Some(i) if i + 1 == s.len() && i > 0 => (&s[..i - 1], "+"),
            _ => ("", s),
        }
    } else {
        ("", s)
    };
    let mut mods = KeyModifiers::NONE;
    for m in mod_part.split('+').filter(|m| !m.is_empty()) {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "c" | "control" => mods |= KeyModifiers::CONTROL,
            "alt" | "meta" | "m" | "a" => mods |= KeyModifiers::ALT,
            "shift" | "s" => mods |= KeyModifiers::SHIFT,
            _ => return None,
        }
    }
    let lower = key_part.to_ascii_lowercase();
    let code = match lower.as_str() {
        "left" => KeyCode::Left,
        "right" => KeyCode::Right,
        "up" => KeyCode::Up,
        "down" => KeyCode::Down,
        "enter" | "return" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "backtab" => KeyCode::BackTab,
        "esc" | "escape" => KeyCode::Esc,
        "space" => KeyCode::Char(' '),
        "backspace" | "bs" => KeyCode::Backspace,
        "delete" | "del" => KeyCode::Delete,
        "insert" | "ins" => KeyCode::Insert,
        "home" => KeyCode::Home,
        "end" => KeyCode::End,
        "pageup" | "pgup" => KeyCode::PageUp,
        "pagedown" | "pgdn" => KeyCode::PageDown,
        f if f.starts_with('f') && f.len() > 1 && f[1..].chars().all(|c| c.is_ascii_digit()) => {
            KeyCode::F(f[1..].parse().ok()?)
        }
        _ => {
            let mut chars = key_part.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            KeyCode::Char(c)
        }
    };
    Some(KeySpec { code, mods })
}

/// Terminals report shift+a as Char('A') with or without SHIFT. Fold that so
/// "H" and "shift+h" both match, and ctrl/alt chars match case-insensitively.
fn normalize(code: KeyCode, mods: KeyModifiers) -> (KeyCode, KeyModifiers) {
    let mut mods = mods & (KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SHIFT);
    match code {
        KeyCode::Char(c) => {
            if mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) && c.is_ascii_alphabetic()
            {
                if c.is_ascii_uppercase() {
                    mods |= KeyModifiers::SHIFT;
                }
                (KeyCode::Char(c.to_ascii_lowercase()), mods)
            } else {
                // The character already carries shift.
                mods.remove(KeyModifiers::SHIFT);
                (KeyCode::Char(c), mods)
            }
        }
        KeyCode::BackTab => (KeyCode::BackTab, mods - KeyModifiers::SHIFT),
        other => (other, mods),
    }
}

pub fn matches(spec: &KeySpec, ev: &KeyEvent) -> bool {
    let (mut code, mut mods) = (spec.code, spec.mods);
    // shift+h in a spec means 'H'
    if let KeyCode::Char(c) = code
        && mods.contains(KeyModifiers::SHIFT)
        && !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        code = KeyCode::Char(c.to_ascii_uppercase());
        mods -= KeyModifiers::SHIFT;
    }
    normalize(code, mods) == normalize(ev.code, ev.modifiers)
}

/// Keycaps for a key press, e.g. ["Ctrl", "B"] or ["Alt", "U"] or ["Enter"].
pub fn caps(k: &KeyEvent) -> Vec<String> {
    let mut v = vec![];
    let m = k.modifiers;
    if m.contains(KeyModifiers::CONTROL) {
        v.push("Ctrl".to_string());
    }
    if m.contains(KeyModifiers::ALT) {
        v.push("Alt".to_string());
    }
    let upper = matches!(k.code, KeyCode::Char(c) if c.is_ascii_uppercase());
    let symbol = matches!(k.code, KeyCode::Char(c) if !c.is_alphabetic());
    if (m.contains(KeyModifiers::SHIFT) && !symbol) || upper {
        v.push("Shift".to_string());
    }
    v.push(match k.code {
        KeyCode::Char(' ') => "Space".into(),
        KeyCode::Char(c) => c.to_uppercase().to_string(),
        KeyCode::Enter => "Enter".into(),
        KeyCode::Esc => "Esc".into(),
        KeyCode::Tab | KeyCode::BackTab => "Tab".into(),
        KeyCode::Backspace => "Backspace".into(),
        KeyCode::Left => "←".into(),
        KeyCode::Right => "→".into(),
        KeyCode::Up => "↑".into(),
        KeyCode::Down => "↓".into(),
        KeyCode::F(n) => format!("F{n}"),
        _ => "?".into(),
    });
    v.dedup();
    v
}

/// Keycaps for a config key spec like "ctrl+b".
pub fn spec_caps(spec: &str) -> Vec<String> {
    match parse_spec(spec) {
        Some(s) => caps(&KeyEvent::new(s.code, s.mods)),
        None => vec![spec.to_string()],
    }
}

pub fn describe(spec: &str) -> String {
    spec.replace("ctrl+", "C-")
        .replace("alt+", "M-")
        .replace("shift+", "S-")
}

fn modifier_param(mods: KeyModifiers) -> u8 {
    let mut p = 1;
    if mods.contains(KeyModifiers::SHIFT) {
        p += 1;
    }
    if mods.contains(KeyModifiers::ALT) {
        p += 2;
    }
    if mods.contains(KeyModifiers::CONTROL) {
        p += 4;
    }
    p
}

/// Bytes for a key, xterm style. `app_cursor` = DECCKM (arrows send ESC O x).
pub fn encode_key(ev: &KeyEvent, app_cursor: bool) -> Vec<u8> {
    let mods = ev.modifiers;
    let alt = mods.contains(KeyModifiers::ALT);
    let ctrl = mods.contains(KeyModifiers::CONTROL);
    let shift = mods.contains(KeyModifiers::SHIFT);
    let mut out = Vec::new();

    let csi_mod = |out: &mut Vec<u8>, final_byte: u8, ss3: bool| {
        let p = modifier_param(mods);
        if p > 1 {
            out.extend_from_slice(format!("\x1b[1;{}", p).as_bytes());
            out.push(final_byte);
        } else if ss3 {
            out.extend_from_slice(&[0x1b, b'O', final_byte]);
        } else {
            out.extend_from_slice(&[0x1b, b'[', final_byte]);
        }
    };
    let tilde = |out: &mut Vec<u8>, n: u8| {
        let p = modifier_param(mods);
        if p > 1 {
            out.extend_from_slice(format!("\x1b[{};{}~", n, p).as_bytes());
        } else {
            out.extend_from_slice(format!("\x1b[{}~", n).as_bytes());
        }
    };

    match ev.code {
        KeyCode::Char(c) => {
            if alt {
                out.push(0x1b);
            }
            if ctrl {
                let b = match c {
                    'a'..='z' => Some(c as u8 - b'a' + 1),
                    'A'..='Z' => Some(c as u8 - b'A' + 1),
                    ' ' | '@' | '2' => Some(0),
                    '[' | '3' => Some(0x1b),
                    '\\' | '4' => Some(0x1c),
                    ']' | '5' => Some(0x1d),
                    '^' | '6' => Some(0x1e),
                    '_' | '-' | '7' => Some(0x1f),
                    '?' | '8' => Some(0x7f),
                    _ => None,
                };
                match b {
                    Some(b) => out.push(b),
                    None => out.extend_from_slice(c.to_string().as_bytes()),
                }
            } else {
                out.extend_from_slice(c.to_string().as_bytes());
            }
        }
        KeyCode::Enter => {
            // shift+enter / alt+enter: ESC CR, which Claude Code, codex and
            // most readline-ish prompts read as "newline, don't submit".
            if alt || shift {
                out.push(0x1b);
            }
            out.push(b'\r');
        }
        KeyCode::Tab => {
            if alt {
                out.push(0x1b);
            }
            if shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                out.push(b'\t');
            }
        }
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Backspace => {
            if alt {
                out.push(0x1b);
            }
            out.push(if ctrl { 0x08 } else { 0x7f });
        }
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Up => csi_mod(&mut out, b'A', app_cursor),
        KeyCode::Down => csi_mod(&mut out, b'B', app_cursor),
        KeyCode::Right => csi_mod(&mut out, b'C', app_cursor),
        KeyCode::Left => csi_mod(&mut out, b'D', app_cursor),
        KeyCode::Home => csi_mod(&mut out, b'H', app_cursor),
        KeyCode::End => csi_mod(&mut out, b'F', app_cursor),
        KeyCode::Insert => tilde(&mut out, 2),
        KeyCode::Delete => tilde(&mut out, 3),
        KeyCode::PageUp => tilde(&mut out, 5),
        KeyCode::PageDown => tilde(&mut out, 6),
        KeyCode::F(n) => match n {
            1..=4 => {
                let f = b"PQRS"[(n - 1) as usize];
                let p = modifier_param(mods);
                if p > 1 {
                    out.extend_from_slice(format!("\x1b[1;{}", p).as_bytes());
                    out.push(f);
                } else {
                    out.extend_from_slice(&[0x1b, b'O', f]);
                }
            }
            5 => tilde(&mut out, 15),
            6 => tilde(&mut out, 17),
            7 => tilde(&mut out, 18),
            8 => tilde(&mut out, 19),
            9 => tilde(&mut out, 20),
            10 => tilde(&mut out, 21),
            11 => tilde(&mut out, 23),
            12 => tilde(&mut out, 24),
            _ => {}
        },
        _ => {}
    }
    out
}

/// SGR (1006) mouse report, coordinates relative to the pane's inner area.
pub fn encode_mouse_sgr(ev: &MouseEvent, col: u16, row: u16) -> Option<Vec<u8>> {
    let mut mods = 0;
    if ev.modifiers.contains(KeyModifiers::SHIFT) {
        mods += 4;
    }
    if ev.modifiers.contains(KeyModifiers::ALT) {
        mods += 8;
    }
    if ev.modifiers.contains(KeyModifiers::CONTROL) {
        mods += 16;
    }
    let btn = |b: MouseButton| match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let (code, release) = match ev.kind {
        MouseEventKind::Down(b) => (btn(b), false),
        MouseEventKind::Up(b) => (btn(b), true),
        MouseEventKind::Drag(b) => (btn(b) + 32, false),
        MouseEventKind::Moved => (35, false),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        MouseEventKind::ScrollLeft => (66, false),
        MouseEventKind::ScrollRight => (67, false),
    };
    Some(
        format!(
            "\x1b[<{};{};{}{}",
            code + mods,
            col + 1,
            row + 1,
            if release { 'm' } else { 'M' }
        )
        .into_bytes(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEventKind;

    fn ev(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: mods,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    #[test]
    fn parse_and_match() {
        let s = parse_spec("ctrl+b").unwrap();
        assert!(matches(&s, &ev(KeyCode::Char('b'), KeyModifiers::CONTROL)));
        assert!(!matches(&s, &ev(KeyCode::Char('b'), KeyModifiers::NONE)));
        let s = parse_spec("H").unwrap();
        assert!(matches(&s, &ev(KeyCode::Char('H'), KeyModifiers::SHIFT)));
        assert!(matches(&s, &ev(KeyCode::Char('H'), KeyModifiers::NONE)));
        let s = parse_spec("shift+h").unwrap();
        assert!(matches(&s, &ev(KeyCode::Char('H'), KeyModifiers::SHIFT)));
        let s = parse_spec("|").unwrap();
        assert!(matches(&s, &ev(KeyCode::Char('|'), KeyModifiers::SHIFT)));
        let s = parse_spec("-").unwrap();
        assert_eq!(s.code, KeyCode::Char('-'));
        let s = parse_spec("ctrl++").unwrap();
        assert_eq!(s.code, KeyCode::Char('+'));
        let s = parse_spec("alt+left").unwrap();
        assert!(matches(&s, &ev(KeyCode::Left, KeyModifiers::ALT)));
        assert_eq!(parse_spec("f5").unwrap().code, KeyCode::F(5));
    }

    #[test]
    fn encoding() {
        assert_eq!(
            encode_key(&ev(KeyCode::Char('c'), KeyModifiers::CONTROL), false),
            vec![3]
        );
        assert_eq!(
            encode_key(&ev(KeyCode::Up, KeyModifiers::NONE), false),
            b"\x1b[A"
        );
        assert_eq!(
            encode_key(&ev(KeyCode::Up, KeyModifiers::NONE), true),
            b"\x1bOA"
        );
        assert_eq!(
            encode_key(&ev(KeyCode::Right, KeyModifiers::CONTROL), false),
            b"\x1b[1;5C"
        );
        assert_eq!(
            encode_key(&ev(KeyCode::Enter, KeyModifiers::SHIFT), false),
            b"\x1b\r"
        );
        assert_eq!(
            encode_key(&ev(KeyCode::Char('x'), KeyModifiers::ALT), false),
            b"\x1bx"
        );
    }
}

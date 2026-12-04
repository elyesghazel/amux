//! The tray (screens 42 and 48): an open ring, an amber dot and a count when
//! an agent needs you, and a menu the page describes from its settings.
//!
//! The page describes it with `tray_update`, one of the things it may ask of
//! the shell (see `notify` and `shell`), granted to the daemons' origins and
//! heard only from the window on screen. The model is plain text, bounded and
//! cleaned here. A click sends the entry's id back to the page as an event;
//! the shell itself acts only on its own entries: the environments, "Show" and
//! "Quit".

use std::f64::consts::PI;
use std::panic::{AssertUnwindSafe, catch_unwind};

use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;
use tauri::image::Image;
use tauri::ipc::CapabilityBuilder;
use tauri::menu::{CheckMenuItem, IconMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, Url, Wry};

use crate::shell::{self, Shell};

const TRAY: &str = "perch";
const MAX_ITEMS: usize = 48;
const MAX_TEXT: usize = 96;
const MAX_ID: usize = 32;
/// Ids from the page carry this prefix in the menu, so none of them can pass
/// for one of the shell's own.
const PAGE: &str = "page:";
const SHOW: &str = "shell:show";
const QUIT: &str = "shell:quit";
const ENV: &str = "shell:env:";

const RING: [u8; 3] = [0xa1, 0xa1, 0xa6];
const AMBER: [u8; 3] = [0xe0, 0xb0, 0x56];
const ICON: u32 = 32;

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Item {
    id: Option<String>,
    label: String,
    ring: Option<f64>,
    separator: bool,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct Model {
    attention: bool,
    count: Option<u32>,
    tooltip: String,
    items: Vec<Item>,
}

/// One line without control or direction characters, at most `MAX_TEXT`.
fn line(text: &str) -> String {
    clean(text, MAX_TEXT)
}

/// One line without control or direction characters, at most `max` long.
pub fn clean(text: &str, max: usize) -> String {
    text.chars()
        .map(|c| match c {
            c if c.is_control() => ' ',
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' => ' ',
            '\u{2060}'..='\u{2069}' | '\u{feff}' => ' ',
            // Soft hyphen, interlinear marks and the invisible tag letters.
            '\u{00ad}' | '\u{180e}' | '\u{fff9}'..='\u{fffb}' => ' ',
            '\u{e0000}'..='\u{e007f}' => ' ',
            c => c,
        })
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

fn is_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b':' | b'-'))
}

/// The model as it may be shown.
fn checked(mut model: Model) -> Result<Model> {
    ensure!(model.items.len() <= MAX_ITEMS, "too many tray entries");
    model.tooltip = line(&model.tooltip);
    model.count = model.count.filter(|n| *n > 0).map(|n| n.min(999));
    for item in &mut model.items {
        ensure!(item.id.as_deref().is_none_or(is_id), "not a tray entry id");
        item.label = line(&item.label);
        item.ring = item
            .ring
            .filter(|r| r.is_finite())
            .map(|r| r.clamp(0.0, 100.0));
    }
    Ok(model)
}

/// Menu text: a single `&` would be taken as a shortcut mark.
fn menu_text(label: &str) -> String {
    label.replace('&', "&&")
}

/// The script that hands a clicked entry back to the page.
fn click_script(id: &str) -> Option<String> {
    // `is_id` leaves nothing that could end the string.
    is_id(id).then(|| {
        format!("window.dispatchEvent(new CustomEvent('perch-tray', {{ detail: '{id}' }}));")
    })
}

/// A square RGBA picture, painted by a function of the pixel centre in
/// units of the picture (0 to 1), with 3x3 supersampling.
fn paint(size: u32, at: impl Fn(f64, f64) -> Option<([u8; 3], f64)>) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (mut sum, mut alpha) = ([0.0f64; 3], 0.0f64);
            for sy in 0..3 {
                for sx in 0..3 {
                    let px = (f64::from(x) + (f64::from(sx) + 0.5) / 3.0) / f64::from(size);
                    let py = (f64::from(y) + (f64::from(sy) + 0.5) / 3.0) / f64::from(size);
                    if let Some((color, a)) = at(px, py) {
                        for (s, c) in sum.iter_mut().zip(color) {
                            *s += f64::from(c) * a;
                        }
                        alpha += a;
                    }
                }
            }
            for s in sum {
                rgba.push(if alpha > 0.0 {
                    (s / alpha).round() as u8
                } else {
                    0
                });
            }
            rgba.push((alpha / 9.0 * 255.0).round() as u8);
        }
    }
    rgba
}

/// Digits and `+`, 3 wide and 5 high, one row of bits each.
const GLYPHS: [[u8; 5]; 11] = [
    [7, 5, 5, 5, 7],
    [2, 6, 2, 2, 7],
    [7, 1, 7, 4, 7],
    [7, 1, 7, 1, 7],
    [5, 5, 7, 1, 1],
    [7, 4, 7, 1, 7],
    [7, 4, 7, 5, 7],
    [7, 1, 1, 1, 1],
    [7, 5, 7, 5, 7],
    [7, 5, 7, 1, 7],
    [0, 2, 7, 2, 0],
];
const PLUS: usize = 10;
const INK: [u8; 3] = [0x1c, 0x17, 0x0f];
/// The badge in the lower right corner, in pixels of the icon.
const BADGE: (f64, f64, f64) = (21.0, 21.0, 11.0);

/// Whether the pixel centre at `x`, `y` (pixels of the icon) is part of the
/// number in the badge. Above nine it reads `9+`.
fn number(count: u32, x: f64, y: f64) -> bool {
    let (glyphs, scale): (&[usize], f64) = match count {
        0..=9 => (&[count as usize], 3.0),
        _ => (&[9, PLUS], 2.0),
    };
    let width = (glyphs.len() as f64 * 4.0 - 1.0) * scale;
    let col = ((x - (BADGE.0 - width / 2.0).floor()) / scale).floor();
    let row = ((y - (BADGE.1 - 2.5 * scale).floor()) / scale).floor();
    if col < 0.0 || row < 0.0 || row >= 5.0 {
        return false;
    }
    let (col, row) = (col as usize, row as usize);
    let Some(&glyph) = glyphs.get(col / 4) else {
        return false;
    };
    col % 4 < 3 && GLYPHS[glyph][row] & (4 >> (col % 4)) != 0
}

/// The open ring of the logo (`assets/`, a 64 unit box). When something needs
/// you: the amber dot in its gap, or, with a count to show, a badge instead.
fn logo(attention: bool, count: Option<u32>) -> Vec<u8> {
    const R: f64 = 20.0;
    const HALF: f64 = 3.5;
    // The arc runs clockwise on screen from -10 to 280 degrees.
    let (start, end) = (-10.0 * PI / 180.0, 280.0 * PI / 180.0);
    let cap = move |angle: f64| (32.0 + R * angle.cos(), 32.0 + R * angle.sin());
    paint(ICON, move |px, py| {
        if let Some(count) = count {
            let (x, y) = (px * f64::from(ICON), py * f64::from(ICON));
            if (x - BADGE.0).hypot(y - BADGE.1) <= BADGE.2 {
                let color = if number(count, x, y) { INK } else { AMBER };
                return Some((color, 1.0));
            }
        }
        // Zoomed a little into the box: tray icons are tiny.
        let (x, y) = (8.0 + px * 48.0, 8.0 + py * 48.0);
        if attention && count.is_none() && (x - 46.14).hypot(y - 17.86) <= 6.5 {
            return Some((AMBER, 1.0));
        }
        let angle = (y - 32.0).atan2(x - 32.0);
        let turned = (angle - start).rem_euclid(2.0 * PI);
        let on_arc = turned <= end - start && ((x - 32.0).hypot(y - 32.0) - R).abs() <= HALF;
        let on_cap = [start, end].iter().any(|&a| {
            let (cx, cy) = cap(a);
            (x - cx).hypot(y - cy) <= HALF
        });
        (on_arc || on_cap).then_some((RING, 1.0))
    })
}

/// A usage ring for a menu entry: `percent` of it filled, from the top.
fn gauge(percent: f64) -> Vec<u8> {
    let full = percent >= 100.0;
    paint(ICON, move |px, py| {
        let (x, y) = (px - 0.5, py - 0.5);
        if (x.hypot(y) - 0.34).abs() > 0.09 {
            return None;
        }
        let turn = (x.atan2(-y) / (2.0 * PI)).rem_euclid(1.0);
        let filled = turn * 100.0 <= percent;
        let color = if full { AMBER } else { RING };
        Some((color, if filled { 1.0 } else { 0.28 }))
    })
}

fn image(rgba: Vec<u8>) -> Image<'static> {
    Image::new_owned(rgba, ICON, ICON)
}

fn menu(app: &AppHandle, model: &Model) -> tauri::Result<Menu<Wry>> {
    let menu = Menu::new(app)?;
    for (n, entry) in model.items.iter().enumerate() {
        let item: Box<dyn IsMenuItem<Wry>> = if entry.separator {
            Box::new(PredefinedMenuItem::separator(app)?)
        } else {
            let id = match &entry.id {
                Some(id) => format!("{PAGE}{id}"),
                None => format!("info:{n}"),
            };
            let text = menu_text(&entry.label);
            let enabled = entry.id.is_some();
            match entry.ring {
                Some(percent) => Box::new(IconMenuItem::with_id(
                    app,
                    id,
                    text,
                    enabled,
                    Some(image(gauge(percent))),
                    None::<&str>,
                )?),
                None => Box::new(MenuItem::with_id(app, id, text, enabled, None::<&str>)?),
            }
        };
        menu.append(item.as_ref())?;
    }
    if !model.items.is_empty() {
        menu.append(&PredefinedMenuItem::separator(app)?)?;
    }
    // The shell's own, so an environment whose page is old or gone can still
    // be left.
    let environments = app
        .try_state::<Shell>()
        .map(|s| s.menu_entries())
        .unwrap_or_default();
    if environments.len() > 1 {
        for (name, current) in environments {
            let text = menu_text(&line(&name));
            menu.append(&CheckMenuItem::with_id(
                app,
                format!("{ENV}{name}"),
                text,
                true,
                current,
                None::<&str>,
            )?)?;
        }
        menu.append(&PredefinedMenuItem::separator(app)?)?;
    }
    let own = [
        (SHOW, "Show perch"),
        ("page:tray-settings", "Tray settings…"),
        (QUIT, "Quit (agents keep running)"),
    ];
    for (id, text) in own {
        menu.append(&MenuItem::with_id(app, id, text, true, None::<&str>)?)?;
    }
    Ok(menu)
}

pub fn show_window(app: &AppHandle) {
    if let Some(window) = shell::window(app) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn clicked(app: &AppHandle, id: &str) {
    if id == QUIT {
        app.exit(0);
        return;
    }
    if id == SHOW {
        show_window(app);
        return;
    }
    if let Some(name) = id.strip_prefix(ENV) {
        show_window(app);
        if let Err(e) = shell::switch(app, name, shell::By::User) {
            eprintln!("perch-desktop: {e:#}");
        }
        // The click ticked the entry; the tick follows what is shown.
        reset(app);
        return;
    }
    let Some(id) = id.strip_prefix(PAGE) else {
        return;
    };
    // Every page entry is something to look at or to confirm.
    show_window(app);
    if let (Some(script), Some(window)) = (click_script(id), shell::window(app))
        && let Err(e) = window.eval(&script)
    {
        eprintln!("perch-desktop: can't pass a tray click to the page: {e}");
    }
}

fn build(app: &AppHandle) -> tauri::Result<()> {
    TrayIconBuilder::with_id(TRAY)
        .icon(image(logo(false, None)))
        .tooltip("perch")
        .menu(&menu(app, &Model::default())?)
        .on_menu_event(|app, event| clicked(app, event.id().as_ref()))
        .build(app)?;
    Ok(())
}

/// Create the tray. On Linux the indicator library is loaded when first used
/// and panics if it isn't installed; the app then runs without a tray.
pub fn create(app: &AppHandle) -> Result<()> {
    catch_unwind(AssertUnwindSafe(|| build(app)))
        .map_err(|_| anyhow!("no tray on this system (is libayatana-appindicator installed?)"))??;
    Ok(())
}

/// A URL pattern for exactly the daemon's origin.
pub fn origin_pattern(daemon: &Url) -> Option<String> {
    let host = daemon.host_str()?;
    // `:` and the brackets of an IPv6 address mean something in a pattern.
    let host = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => format!("[{}]", v6.replace(':', "\\:")),
        None => host.to_string(),
    };
    let port = daemon.port().map(|p| format!(":{p}")).unwrap_or_default();
    Some(format!("{}://{host}{port}", daemon.scheme()))
}

/// Let the daemons' pages in the app's windows notify, and draw the tray when
/// there is one.
pub fn grant(app: &AppHandle, daemons: &[Url], tray: bool) -> Result<()> {
    let mut capability = CapabilityBuilder::new("page")
        .local(false)
        .window("env-*")
        .permission("allow-desktop-notify");
    if tray {
        capability = capability.permission("allow-tray-update");
    }
    let mut any = false;
    for pattern in daemons.iter().filter_map(origin_pattern) {
        capability = capability.remote(pattern);
        any = true;
    }
    if any {
        app.add_capability(capability)?;
    }
    Ok(())
}

/// Draw `model`.
fn show(app: &AppHandle, model: &Model) -> Result<(), String> {
    let Some(tray) = app.tray_by_id(TRAY) else {
        return Err("there is no tray".to_string());
    };
    (|| -> tauri::Result<()> {
        tray.set_menu(Some(menu(app, model)?))?;
        // The count is part of the picture: many trays show no text beside it.
        tray.set_icon(Some(image(logo(model.attention, model.count))))?;
        let tooltip = if model.tooltip.is_empty() {
            "perch"
        } else {
            &model.tooltip
        };
        tray.set_tooltip(Some(tooltip))?;
        Ok(())
    })()
    .map_err(|e| e.to_string())
}

/// Back to the shell's own entries: no page has described anything.
pub fn reset(app: &AppHandle) {
    if app.tray_by_id(TRAY).is_some()
        && let Err(e) = show(app, &Model::default())
    {
        eprintln!("perch-desktop: can't draw the tray: {e}");
    }
}

#[tauri::command]
pub fn tray_update(app: AppHandle, window: tauri::Window, model: Model) -> Result<(), String> {
    if !shell::is_daemon_window(&app, window.label()) {
        return Err("not the window on screen".to_string());
    }
    show(&app, &checked(model).map_err(|e| e.to_string())?)
}

#[cfg(test)]
mod tests {
    use tauri::utils::url::UrlPattern;

    use super::*;

    fn item(id: Option<&str>, label: &str) -> Item {
        Item {
            id: id.map(str::to_string),
            label: label.to_string(),
            ..Item::default()
        }
    }

    #[test]
    fn the_page_is_matched_on_the_daemons_origin_only() {
        for (daemon, others) in [
            (
                "https://box.example.net/#pair=ABC",
                [
                    "http://box.example.net/",
                    "https://box.example.net:444/",
                    "https://a.box.example.net/",
                ],
            ),
            (
                "http://127.0.0.1:4100/",
                [
                    "http://127.0.0.1:4101/",
                    "http://127.0.0.1/",
                    "https://127.0.0.1:4100/",
                ],
            ),
            (
                "http://[::1]:4100/",
                [
                    "http://[::1]:4101/",
                    "http://[::2]:4100/",
                    "http://127.0.0.1:4100/",
                ],
            ),
        ] {
            let daemon: Url = daemon.parse().unwrap();
            let pattern: UrlPattern = origin_pattern(&daemon).unwrap().parse().unwrap();
            assert!(pattern.test(&daemon), "{daemon}");
            let deeper = daemon.join("/some/path?q=1#frag").unwrap();
            assert!(pattern.test(&deeper), "{deeper}");
            for other in others {
                assert!(!pattern.test(&other.parse().unwrap()), "{daemon} {other}");
            }
        }
    }

    #[test]
    fn a_model_is_bounded_and_cleaned() {
        let model = checked(Model {
            attention: true,
            count: Some(5000),
            tooltip: "a\nb\u{202e}c".into(),
            items: vec![Item {
                ring: Some(250.0),
                ..item(Some("open:12"), &"x".repeat(500))
            }],
        })
        .unwrap();
        assert_eq!(model.count, Some(999));
        assert_eq!(model.tooltip, "a b c");
        assert_eq!(model.items[0].label.len(), MAX_TEXT);
        assert_eq!(model.items[0].ring, Some(100.0));

        let many = Model {
            items: vec![Item::default(); MAX_ITEMS + 1],
            ..Model::default()
        };
        assert!(checked(many).is_err());
        for bad in ["", "a'b", "a b", "Quit", &"a".repeat(33)] {
            let model = Model {
                items: vec![item(Some(bad), "x")],
                ..Model::default()
            };
            assert!(checked(model).is_err(), "{bad:?}");
            assert!(click_script(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn a_click_reaches_the_page_as_an_event() {
        assert_eq!(
            click_script("reset:0123456789abcdef").unwrap(),
            "window.dispatchEvent(new CustomEvent('perch-tray', { detail: 'reset:0123456789abcdef' }));"
        );
        assert_eq!(menu_text("R&D"), "R&&D");
    }

    #[test]
    fn the_icon_carries_the_count() {
        let ink = |rgba: &[u8]| {
            rgba.chunks(4)
                .filter(|p| p[..3] == INK && p[3] == 255)
                .count()
        };
        assert_eq!(ink(&logo(true, None)), 0);
        // The badge replaces the dot: nothing amber above it.
        let top = (ICON * 9 * 4) as usize;
        assert!(logo(true, None)[..top].chunks(4).any(|p| p[..3] == AMBER));
        assert!(
            !logo(true, Some(1))[..top]
                .chunks(4)
                .any(|p| p[..3] == AMBER)
        );
        let icons: Vec<_> = (1..=10).map(|n| logo(true, Some(n))).collect();
        for (a, icon) in icons.iter().enumerate() {
            assert!(ink(icon) > 20, "{}", a + 1);
            for other in &icons[a + 1..] {
                assert_ne!(icon, other, "{}", a + 1);
            }
        }
        // Everything above nine reads the same.
        assert_eq!(logo(true, Some(10)), logo(true, Some(999)));
    }

    #[test]
    fn the_dot_is_drawn_only_when_something_needs_you() {
        let amber = |rgba: Vec<u8>| {
            rgba.chunks(4)
                .filter(|p| p[..3] == AMBER && p[3] == 255)
                .count()
        };
        assert_eq!(amber(logo(false, None)), 0);
        assert!(amber(logo(true, None)) > 20);
        assert_eq!(logo(true, None).len(), (ICON * ICON * 4) as usize);
        assert_eq!(amber(gauge(40.0)), 0);
        assert!(amber(gauge(100.0)) > 100);
    }
}

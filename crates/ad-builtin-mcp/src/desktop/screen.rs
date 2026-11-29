//! The pure parts of the desktop tool (the old desktop.js): key names, and the mapping
//! between screenshot pixels and physical screen pixels.

use anyhow::{bail, ensure};
use serde::Deserialize;

/// Screenshots are scaled down to fit this box (never up), which keeps image tokens near
/// 1.2K.
pub const VIEW_MAX: (f64, f64) = (1280.0, 800.0);

/// A display in physical pixels, as the helper reports it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct Display {
    pub index: u32,
    pub name: String,
    pub primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Rounds halves up, as the old app's `Math.round` did.
fn round(value: f64) -> i32 {
    (value + 0.5).floor() as i32
}

/// The size an area's screenshot is sent at.
pub fn view_for(width: i32, height: i32) -> (i32, i32) {
    let (width, height) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let scale = (VIEW_MAX.0 / width).min(VIEW_MAX.1 / height).min(1.0);
    (round(width * scale).max(1), round(height * scale).max(1))
}

/// The physical screen pixel of a point in a display's screenshot.
pub fn to_screen(display: &Display, x: f64, y: f64) -> anyhow::Result<(i32, i32)> {
    let (width, height) = view_for(display.width, display.height);
    ensure!(
        x.is_finite() && y.is_finite(),
        "x と y は数値で指定してください"
    );
    ensure!(
        x >= 0.0 && y >= 0.0 && x < f64::from(width) && y < f64::from(height),
        "({x}, {y}) はスクリーンショットの範囲外です（幅 {width}、高さ {height}）"
    );
    let map = |value: f64, view: i32, full: i32| {
        round(value * f64::from(full) / f64::from(view)).min(full - 1)
    };
    Ok((
        display.x + map(x, width, display.width),
        display.y + map(y, height, display.height),
    ))
}

/// A physical screen point in a display's screenshot pixels.
pub fn to_view(display: &Display, x: i32, y: i32) -> (i32, i32) {
    let (width, height) = view_for(display.width, display.height);
    let map = |value: i32, view: i32, full: i32| {
        round(f64::from(value) * f64::from(view) / f64::from(full.max(1)))
    };
    (
        map(x - display.x, width, display.width),
        map(y - display.y, height, display.height),
    )
}

/// The display holding a rectangle's center, else the nearest one.
pub fn display_for(displays: &[Display], rect: Rect) -> Option<&Display> {
    let cx = f64::from(rect.x) + f64::from(rect.width) / 2.0;
    let cy = f64::from(rect.y) + f64::from(rect.height) / 2.0;
    let distance = |display: &Display| {
        let left = f64::from(display.x);
        let top = f64::from(display.y);
        let dx = (left - cx)
            .max(0.0)
            .max(cx - (left + f64::from(display.width)));
        let dy = (top - cy)
            .max(0.0)
            .max(cy - (top + f64::from(display.height)));
        dx * dx + dy * dy
    };
    displays
        .iter()
        .min_by(|a, b| distance(a).total_cmp(&distance(b)))
}

/// One key of a combination: a virtual-key code, or a character the keyboard layout
/// must resolve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Code(u16),
    Char(char),
}

/// Windows virtual-key codes by name; single letters and digits are handled separately.
fn named_key(name: &str) -> Option<Key> {
    let code = match name {
        "ctrl" | "control" => 0x11,
        "shift" => 0x10,
        "alt" | "option" => 0x12,
        "win" | "windows" | "super" | "meta" | "cmd" | "command" => 0x5b,
        "enter" | "return" => 0x0d,
        "esc" | "escape" => 0x1b,
        "tab" => 0x09,
        "space" => 0x20,
        "backspace" => 0x08,
        "delete" | "del" => 0x2e,
        "insert" | "ins" => 0x2d,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "up" | "arrowup" => 0x26,
        "down" | "arrowdown" => 0x28,
        "left" | "arrowleft" => 0x25,
        "right" | "arrowright" => 0x27,
        "printscreen" | "prtsc" => 0x2c,
        "capslock" => 0x14,
        "numlock" => 0x90,
        "scrolllock" => 0x91,
        "pause" => 0x13,
        "menu" | "apps" | "contextmenu" => 0x5d,
        "volumeup" => 0xaf,
        "volumedown" => 0xae,
        "volumemute" => 0xad,
        // Japanese keyboard: 半角/全角 toggles the IME, 変換, 無変換.
        "kanji" | "hankaku" | "zenkaku" => 0x19,
        "henkan" | "convert" => 0x1c,
        "muhenkan" | "nonconvert" => 0x1d,
        "plus" => return Some(Key::Char('+')),
        "minus" => return Some(Key::Char('-')),
        _ => {
            let number: u16 = name.strip_prefix('f')?.parse().ok()?;
            if !(1..=24).contains(&number) || name != format!("f{number}") {
                return None;
            }
            0x6f + number
        }
    };
    Some(Key::Code(code))
}

fn one_key(part: &str) -> anyhow::Result<Key> {
    let lower = part.to_lowercase();
    if let Some(key) = named_key(&lower) {
        return Ok(key);
    }
    let mut chars = lower.chars();
    if let (Some(c), None) = (chars.next(), chars.next())
        && c.is_ascii_alphanumeric()
    {
        return Ok(Key::Code(c.to_ascii_uppercase() as u16));
    }
    let mut chars = part.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(Key::Char(c)),
        _ => bail!("知らないキー名です: \"{part}\""),
    }
}

/// Parses "ctrl+shift+t", or a space-separated sequence ("ctrl+a ctrl+c") into
/// combinations.
pub fn parse_keys(spec: &str) -> anyhow::Result<Vec<Vec<Key>>> {
    let text = spec.trim();
    ensure!(
        !text.is_empty(),
        "keys を指定してください（例: \"ctrl+s\"、\"alt+tab\"、\"enter\"）"
    );
    text.split_whitespace()
        .map(|combo| {
            // A "+" at the very end (or alone) is the plus key itself: "ctrl++".
            let mut parts = Vec::new();
            let mut start = 0;
            for (at, c) in combo.char_indices() {
                if c == '+' && at + 1 < combo.len() {
                    parts.push(&combo[start..at]);
                    start = at + 1;
                }
            }
            parts.push(&combo[start..]);
            parts.into_iter().map(one_key).collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(x: i32, y: i32, width: i32, height: i32) -> Display {
        Display {
            x,
            y,
            width,
            height,
            ..Display::default()
        }
    }

    #[test]
    fn displays_fit_into_1280x800_without_upscaling() {
        assert_eq!(view_for(1920, 1080), (1280, 720));
        assert_eq!(view_for(2560, 1600), (1280, 800));
        assert_eq!(view_for(1024, 768), (1024, 768));
    }

    #[test]
    fn screenshot_pixels_map_to_physical_pixels() {
        let full_hd = display(0, 0, 1920, 1080);
        let right_4k = display(1920, 0, 3840, 2160);
        assert_eq!(to_screen(&full_hd, 640.0, 360.0).unwrap(), (960, 540));
        assert_eq!(to_screen(&right_4k, 0.0, 0.0).unwrap(), (1920, 0));
        assert_eq!(
            to_screen(&right_4k, 1279.0, 719.0).unwrap(),
            (1920 + 3837, 2157)
        );
        for (x, y) in [(1280.0, 10.0), (-1.0, 10.0)] {
            let error = to_screen(&full_hd, x, y).unwrap_err().to_string();
            assert!(error.contains("範囲外"), "{error}");
        }
        assert!(to_screen(&full_hd, f64::NAN, 0.0).is_err());
        assert_eq!(to_view(&right_4k, 1920 + 1920, 1080), (640, 360));
    }

    #[test]
    fn a_window_belongs_to_the_display_under_or_nearest_to_it() {
        let displays = [display(0, 0, 1920, 1080), display(1920, 0, 3840, 2160)];
        let at = |x, y, width, height| {
            display_for(
                &displays,
                Rect {
                    x,
                    y,
                    width,
                    height,
                },
            )
            .unwrap()
            .x
        };
        assert_eq!(at(2000, 100, 800, 600), 1920);
        assert_eq!(at(-8, -8, 1936, 1048), 0);
        assert_eq!(at(-5000, 0, 100, 100), 0);
        assert!(
            display_for(
                &[],
                Rect {
                    x: 0,
                    y: 0,
                    width: 1,
                    height: 1
                }
            )
            .is_none()
        );
    }

    #[test]
    fn keys_read_combinations_sequences_and_the_plus_key() {
        use Key::{Char, Code};
        let keys = |spec: &str| parse_keys(spec).unwrap();
        assert_eq!(keys("ctrl+s"), [[Code(0x11), Code(0x53)]]);
        assert_eq!(keys("Ctrl+Shift+T"), [[Code(0x11), Code(0x10), Code(0x54)]]);
        assert_eq!(
            keys("ctrl+a ctrl+c"),
            [[Code(0x11), Code(0x41)], [Code(0x11), Code(0x43)]]
        );
        assert_eq!(keys("alt+f4"), [[Code(0x12), Code(0x73)]]);
        assert_eq!(keys("f24"), [[Code(0x87)]]);
        assert_eq!(keys("enter"), [[Code(0x0d)]]);
        assert_eq!(keys("ctrl++"), [[Code(0x11), Char('+')]]);
        assert_eq!(keys("ctrl+plus"), [[Code(0x11), Char('+')]]);
        assert_eq!(keys("ctrl+/"), [[Code(0x11), Char('/')]]);
        assert_eq!(keys("win+1"), [[Code(0x5b), Code(0x31)]]);
        assert_eq!(keys("+"), [[Char('+')]]);
        assert!(parse_keys("  ").unwrap_err().to_string().contains("keys"));
        for unknown in ["ctrl+banana", "f25", "f01", "a+"] {
            assert!(parse_keys(unknown).is_err(), "{unknown}");
        }
    }
}

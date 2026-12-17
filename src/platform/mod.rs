//! What every platform shares: screen frames, key names (as X keysyms, the Linux portal's own
//! language; Windows translates them) and where local data lives. `Desktop` is the platform's.

use std::sync::{Arc, Mutex};

/// How to click.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Click {
    Left,
    Double,
    Right,
}
use std::time::Instant;

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(windows)]
pub mod windows;

#[cfg(target_os = "linux")]
pub use self::linux::Desktop;
#[cfg(windows)]
pub use self::windows::Desktop;

/// The newest frame from the stream, as the compositor sent it (4 bytes per pixel).
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bgr: bool,
    pub raw: Vec<u8>,
    /// When the buffer was dequeued, before any copying.
    pub at: Instant,
}

impl Frame {
    pub fn px(&self, x: u32, y: u32) -> [u8; 3] {
        let i = y as usize * self.stride + x as usize * 4;
        let p = &self.raw[i..i + 3];
        if self.bgr { [p[2], p[1], p[0]] } else { [p[0], p[1], p[2]] }
    }

    pub fn to_rgba(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity((self.width * self.height * 4) as usize);
        for y in 0..self.height {
            for x in 0..self.width {
                let [r, g, b] = self.px(x, y);
                out.extend_from_slice(&[r, g, b, 255]);
            }
        }
        out
    }

    /// Does the square of `r` pixels around (cx, cy) differ from `other`?
    pub fn differs_near(&self, other: &Frame, cx: u32, cy: u32, r: u32) -> bool {
        let (x0, y0) = (cx.saturating_sub(r), cy.saturating_sub(r));
        let (x1, y1) = ((cx + r).min(self.width - 1), (cy + r).min(self.height - 1));
        (y0..=y1).any(|y| (x0..=x1).any(|x| self.px(x, y) != other.px(x, y)))
    }
}

pub type Latest = Arc<Mutex<Option<Frame>>>;
/// Pointer position in stream pixels, from cursor metadata (only in `CursorMode::METADATA`).
pub type Cursor = Arc<Mutex<Option<(i32, i32)>>>;

/// ~/.local/state/paraglide (or $XDG_STATE_HOME/paraglide): local data that never goes in git.
#[cfg(not(windows))]
pub fn state_dir() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(Into::into)
        .unwrap_or_else(|| std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".local/state"));
    base.join("paraglide")
}

/// %LOCALAPPDATA%\paraglide on Windows.
#[cfg(windows)]
pub fn state_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into())).join("paraglide")
}

/// X keysym for a character: Latin-1 maps directly, everything else is 0x01000000 + code point.
pub fn char_keysym(c: char) -> i32 {
    match c {
        '\n' => 0xff0d,
        '\t' => 0xff09,
        ' '..='~' | '\u{a0}'..='\u{ff}' => c as i32,
        _ => 0x0100_0000 + c as i32,
    }
}

/// Keysym for a key name the model or the user says: "enter", "ctrl", "f5", "a"...
pub fn named_keysym(name: &str) -> Option<i32> {
    let n = name.trim().to_lowercase();
    Some(match n.as_str() {
        "enter" | "return" => 0xff0d,
        "tab" => 0xff09,
        "esc" | "escape" => 0xff1b,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "space" => 0x20,
        "up" => 0xff52,
        "down" => 0xff54,
        "left" => 0xff51,
        "right" => 0xff53,
        "home" => 0xff50,
        "end" => 0xff57,
        "pageup" | "page_up" => 0xff55,
        "pagedown" | "page_down" => 0xff56,
        "ctrl" | "control" => 0xffe3,
        "shift" => 0xffe1,
        "alt" => 0xffe9,
        "super" | "meta" | "win" | "cmd" => 0xffeb,
        // XF86 media keys
        "volumeup" | "volume_up" => 0x1008ff13,
        "volumedown" | "volume_down" => 0x1008ff11,
        "mute" | "volumemute" => 0x1008ff12,
        "playpause" | "play" | "pause" => 0x1008ff14,
        "nexttrack" | "next" => 0x1008ff17,
        "prevtrack" | "previous" => 0x1008ff16,
        f if f.len() > 1 && f.starts_with('f') && f[1..].parse::<i32>().is_ok_and(|k| (1..=12).contains(&k)) => 0xffbe + f[1..].parse::<i32>().unwrap() - 1,
        c if c.chars().count() == 1 => char_keysym(c.chars().next().unwrap()),
        _ => return None,
    })
}

//! Instant commands: whole phrases ("scroll down", "next tab", "open firefox") that need no model,
//! and the apps and websites `open` can reach.

#[cfg(windows)]
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Result;

use crate::platform::named_keysym;

/// Requests that need no model: matched as a whole (so "type a message to Sam saying hi" still goes
/// to the model), they run in about a millisecond. `last_scroll` lets "again" and "a little more"
/// repeat a recent scroll.
pub(crate) fn instant(said: &str, last_scroll: Option<i32>) -> Option<Vec<String>> {
    let s: String = said.to_lowercase().chars().filter(|c| !matches!(c, '.' | ',' | '!' | '?')).collect();
    let s = s.trim();
    let s = s.strip_prefix("please ").unwrap_or(s).trim_end_matches(" please");
    let key = match s {
        "next tab" => "ctrl+tab",
        "previous tab" | "last tab" => "ctrl+shift+tab",
        "new tab" | "open a new tab" | "open new tab" => "ctrl+t",
        "close tab" | "close this tab" | "close the tab" => "ctrl+w",
        "reopen tab" | "reopen the tab" | "reopen closed tab" => "ctrl+shift+t",
        "zoom in" => "ctrl+=",
        "zoom out" => "ctrl+-",
        "reset zoom" => "ctrl+0",
        "go back" => "alt+left",
        "go forward" => "alt+right",
        "refresh" | "reload" | "refresh the page" | "reload the page" => "ctrl+r",
        "copy" | "copy that" | "copy it" => "ctrl+c",
        "paste" | "paste it" | "paste that" => "ctrl+v",
        "undo" | "undo that" => "ctrl+z",
        "redo" => "ctrl+shift+z",
        "select all" => "ctrl+a",
        "play music" | "pause music" | "pause the music" | "resume music" | "resume the music" => "playpause",
        "next song" | "next track" | "skip song" | "skip this song" => "next",
        "previous song" | "previous track" | "last song" => "previous",
        "mute" | "unmute" => "mute",
        "volume up" | "louder" => "volumeup",
        "volume down" | "quieter" => "volumedown",
        _ => "",
    };
    if !key.is_empty() {
        return Some(vec![format!("press {key}")]);
    }
    let scroll = |n: i32| format!("scroll {} {}", if n > 0 { "down" } else { "up" }, n.abs());
    let w: Vec<&str> = s.split_whitespace().collect();
    match w.as_slice() {
        ["scroll", dir @ ("up" | "down"), tail @ ..] => {
            let n: i32 = match tail {
                [] => 5,
                ["a", "bit" | "little"] | ["a", "little", "bit"] => 2,
                ["a", "lot"] => 12,
                [n] => n.parse().ok()?,
                _ => return None,
            };
            Some(vec![format!("scroll {dir} {}", n.clamp(1, 15))])
        }
        ["again"] | ["more"] | ["scroll", "more"] | ["keep", "going"] => last_scroll.map(|n| vec![scroll(n)]),
        ["a", "little" | "bit", "more"] => last_scroll.map(|n| vec![scroll(if n.abs() > 1 { n / 2 } else { n })]),
        ["press", keys @ ..] if !keys.is_empty() => {
            let combo = keys.join("+").replace("control", "ctrl");
            keysyms(&combo)?;
            Some(vec![format!("press {combo}")])
        }
        // Short text only: a long "type ..." is more likely a task ("type an email to ...").
        ["type", text @ ..] if (1..=5).contains(&text.len()) => {
            let original = said.trim().trim_end_matches(['.', '!', '?']);
            Some(vec![format!("type \"{}\"", original.split_once(' ')?.1.trim())])
        }
        ["google", q @ ..] if !q.is_empty() => Some(vec![format!("search \"{}\"", q.join(" "))]),
        ["open", what @ ..] if !what.is_empty() => {
            let what = what.join(" ");
            open_target(&what)?;
            Some(vec![format!("open \"{what}\"")])
        }
        _ => None,
    }
}

/// A Google results page usually shows the answer without visiting any site.
pub(crate) fn google_url(q: &str) -> String {
    let enc: String = q
        .trim()
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' => (b as char).to_string(),
            b' ' => "+".into(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("https://www.google.com/search?q={enc}")
}

pub(crate) fn keysyms(combo: &str) -> Option<Vec<i32>> {
    combo.split('+').map(named_keysym).collect()
}

pub(crate) enum Target {
    Url(String),
    App(String), // desktop file id for gtk-launch; on Windows the Start menu shortcut's path
}

/// Open a URL or start an app, without waiting for it.
pub(crate) fn launch(t: &Target) -> Result<()> {
    #[cfg(target_os = "linux")]
    let mut c = match t {
        Target::Url(u) => Command::new("xdg-open").arg(u).spawn()?,
        Target::App(id) => Command::new("gtk-launch").arg(id).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?,
    };
    // No shell, so a URL's & stays part of the URL.
    #[cfg(windows)]
    let mut c = match t {
        Target::Url(u) => Command::new("rundll32").args(["url.dll,FileProtocolHandler", u]).spawn()?,
        Target::App(lnk) => Command::new("explorer").arg(lnk).spawn()?,
    };
    std::thread::spawn(move || c.wait());
    Ok(())
}

/// Installed apps as (Start menu shortcut path, lowercase name), read once.
#[cfg(windows)]
pub(crate) fn apps() -> &'static [(String, String)] {
    static APPS: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
    APPS.get_or_init(|| {
        fn walk(dir: &Path, out: &mut Vec<(String, String)>) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for p in entries.flatten().map(|e| e.path()) {
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) {
                    let name = p.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
                    if !name.contains("uninstall") {
                        out.push((p.to_string_lossy().to_string(), name));
                    }
                }
            }
        }
        let mut out = Vec::new();
        for var in ["APPDATA", "ProgramData"] {
            if let Ok(base) = std::env::var(var) {
                walk(&Path::new(&base).join(r"Microsoft\Windows\Start Menu\Programs"), &mut out);
            }
        }
        out
    })
}

#[cfg(windows)]
pub(crate) fn default_browser() -> Option<(String, String)> {
    None
}

/// Installed apps as (desktop file id, lowercase name), read once.
#[cfg(target_os = "linux")]
pub(crate) fn apps() -> &'static [(String, String)] {
    static APPS: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
    APPS.get_or_init(|| {
        let home = std::env::var("HOME").unwrap_or_default();
        let dirs = [
            format!("{home}/.local/share/applications"),
            format!("{home}/.local/share/flatpak/exports/share/applications"),
            "/var/lib/flatpak/exports/share/applications".into(),
            "/usr/share/applications".into(),
        ];
        let mut out = Vec::new();
        for dir in &dirs {
            let Ok(entries) = std::fs::read_dir(dir) else { continue };
            for p in entries.flatten().map(|e| e.path()) {
                if p.extension().is_none_or(|x| x != "desktop") {
                    continue;
                }
                let Ok(body) = std::fs::read_to_string(&p) else { continue };
                if body.contains("\nNoDisplay=true") {
                    continue;
                }
                let (Some(name), Some(id)) = (body.lines().find_map(|l| l.strip_prefix("Name=")), p.file_stem()) else { continue };
                out.push((id.to_string_lossy().to_string(), name.to_lowercase()));
            }
        }
        out
    })
}

/// The default web browser as (desktop file id, name), from xdg-settings.
#[cfg(target_os = "linux")]
pub(crate) fn default_browser() -> Option<(String, String)> {
    let out = Command::new("xdg-settings").args(["get", "default-web-browser"]).output().ok()?;
    let id = String::from_utf8_lossy(&out.stdout).trim().trim_end_matches(".desktop").to_string();
    apps().iter().find(|(i, _)| *i == id).cloned()
}

/// "github dot com" / "youtube.com" -> a URL; "browser" -> the default browser; otherwise an
/// installed app whose name or id matches (a partial name match picks the shortest name).
pub(crate) fn open_target(what: &str) -> Option<Target> {
    let w = what.trim().to_lowercase().replace(" dot ", ".");
    if w.starts_with("http") || (!w.contains(' ') && w.contains('.')) {
        return Some(Target::Url(if w.starts_with("http") { w } else { format!("https://{w}") }));
    }
    let w = w.strip_prefix("the ").unwrap_or(&w);
    if matches!(w, "browser" | "web browser" | "internet" | "a browser") {
        return Some(default_browser().map_or(Target::Url("https://www.google.com".into()), |(id, _)| Target::App(id)));
    }
    if let Some((id, _)) = apps().iter().find(|(id, name)| {
        let id = id.to_lowercase();
        name == w || id == w || id.ends_with(&format!(".{w}"))
    }) {
        return Some(Target::App(id.clone()));
    }
    // "vs code" -> "Visual Studio Code": every word longer than 2 letters is in the name or id.
    let keys: Vec<&str> = w.split_whitespace().filter(|k| k.len() > 2).collect();
    if keys.is_empty() {
        return None;
    }
    apps()
        .iter()
        .filter(|(id, name)| {
            let id = id.to_lowercase();
            keys.iter().all(|k| name.split_whitespace().any(|n| n == *k) || id.split(['.', '-', '_']).any(|p| p == *k))
        })
        .min_by_key(|(_, name)| name.len())
        .map(|(id, _)| Target::App(id.clone()))
}

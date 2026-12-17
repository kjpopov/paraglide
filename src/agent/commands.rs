//! The commands the agent and the instant rules speak: one line each, like `click 120 45 "Search"`.

use crate::llm::parse_point;
use crate::platform::Click as ClickKind;

pub(crate) const RISKY_WORDS: &[&str] = &[
    "send", "delete", "remove", "erase", "move to trash", "pay", "purchase", "buy", "checkout", "place order",
    "submit", "post", "publish", "transfer", "uninstall", "format", "shut down", "shutdown", "reboot", "restart",
    "sudo", "rm ", "password", "sign out", "log out", "close all", "quit",
];

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Cmd {
    /// x, y in the planner's coordinate space for the screenshot it saw.
    Click { x: f64, y: f64, label: String, how: ClickKind },
    /// Press at `from`, release at `to` (same coordinate space as Click).
    Drag { from: (f64, f64), to: (f64, f64) },
    /// Milliseconds, for an app that needs a moment.
    Wait(u64),
    Type(String),
    Press(String),
    Scroll(i32),
    Open(String),
    Done(String),
    /// A web search in the browser (the query, not a URL).
    Search(String),
    /// Needs the screen: run the screenshot agent on this goal.
    Look(String),
    /// Guide mode: show them how (point at things, explain), never act.
    Show(String),
    /// Guide mode: point at an element with a label, without clicking.
    Point { x: f64, y: f64, label: String },
}

/// Text between the first pair of double quotes, if any.
pub(crate) fn quoted(s: &str) -> Option<String> {
    let a = s.find('"')?;
    let b = s[a + 1..].find('"')?;
    Some(s[a + 1..a + 1 + b].to_string())
}

/// Strip the leading command word and the quotes around the rest: `type "hi"` / `type hi` -> `hi`.
/// Quotes inside stay: `done Click "Log in" to sign in` keeps the whole sentence.
pub(crate) fn rest(line: &str) -> String {
    let r = line.split_once(' ').map_or("", |(_, r)| r).trim();
    match r.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(inner) if !inner.contains('"') => inner.to_string(),
        _ => r.to_string(),
    }
}

pub(crate) fn scroll_steps(words: &[&str]) -> Option<i32> {
    let dir = match *words.get(1)? {
        "down" => 1,
        "up" => -1,
        _ => return None,
    };
    // Wheel clicks, not pixels: the model sometimes asks for "scroll down 300".
    Some(dir * words.get(2).and_then(|n| n.parse::<i32>().ok()).unwrap_or(5).clamp(1, 15))
}

/// One line of the planner's reply. Returns the command and the model's own RISKY flag.
pub(crate) fn parse_line(line: &str) -> Option<(Cmd, bool)> {
    let line = line.trim().trim_start_matches(['-', '*', '`', ' ']).trim_end_matches('`').trim();
    let risky = line.to_lowercase().ends_with("risky");
    let line = if risky { line[..line.len() - 5].trim() } else { line };
    let lower = line.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let cmd = match *words.first()? {
        first @ ("click" | "double" | "rightclick") => {
            let label = quoted(line).unwrap_or_default();
            let (x, y) = parse_point(line.split('"').next().unwrap_or(line))?;
            let how = match first {
                "double" => ClickKind::Double,
                "rightclick" => ClickKind::Right,
                _ => ClickKind::Left,
            };
            Cmd::Click { x, y, label, how }
        }
        "drag" => {
            let n: Vec<f64> = words[1..].iter().filter_map(|w| w.parse().ok()).collect();
            let [x1, y1, x2, y2] = n[..] else { return None };
            Cmd::Drag { from: (x1, y1), to: (x2, y2) }
        }
        "wait" => Cmd::Wait(words.get(1)?.trim_end_matches("ms").parse::<u64>().ok()?.clamp(50, 5000)),
        "type" => Cmd::Type(rest(line)),
        "press" => Cmd::Press(words.get(1)?.to_string()),
        "scroll" => Cmd::Scroll(scroll_steps(&words)?),
        "open" => Cmd::Open(rest(line)),
        "done" => Cmd::Done(rest(line)),
        "search" => Cmd::Search(rest(line)),
        "look" => Cmd::Look(rest(line)),
        "show" => Cmd::Show(rest(line)),
        "point" => {
            let label = quoted(line).unwrap_or_default();
            let n: Vec<f64> = line.split('"').next().unwrap_or(line).split_whitespace().filter_map(|w| w.parse().ok()).collect();
            let [x, y] = n[..] else { return None };
            Cmd::Point { x, y, label }
        }
        _ => return None,
    };
    Some((cmd, risky))
}

/// Keyword list, plus the model's own RISKY flag.
pub(crate) fn is_risky(cmd: &Cmd, flagged: bool) -> bool {
    let text = match cmd {
        Cmd::Click { label, .. } => label.to_lowercase(),
        Cmd::Type(t) => t.to_lowercase(),
        Cmd::Press(k) => k.to_lowercase(),
        _ => String::new(),
    };
    flagged || RISKY_WORDS.iter().any(|w| text.contains(w))
}

/// A command as a planner line, for memory and replay.
pub(crate) fn step_line(cmd: &Cmd) -> String {
    match cmd {
        Cmd::Click { x, y, label, how } => {
            let word = match how {
                ClickKind::Left => "click",
                ClickKind::Double => "double",
                ClickKind::Right => "rightclick",
            };
            format!("{word} {x} {y} \"{label}\"")
        }
        Cmd::Drag { from, to } => format!("drag {} {} {} {}", from.0, from.1, to.0, to.1),
        Cmd::Wait(ms) => format!("wait {ms}"),
        Cmd::Type(t) => format!("type \"{t}\""),
        Cmd::Press(k) => format!("press {k}"),
        Cmd::Scroll(n) => format!("scroll {} {}", if *n > 0 { "down" } else { "up" }, n.abs()),
        Cmd::Open(o) => format!("open \"{o}\""),
        Cmd::Search(q) => format!("search \"{q}\""),
        Cmd::Look(g) => format!("look \"{g}\""),
        Cmd::Show(g) => format!("show \"{g}\""),
        Cmd::Point { x, y, label } => format!("point {x} {y} \"{label}\""),
        Cmd::Done(d) => format!("done \"{d}\""),
    }
}

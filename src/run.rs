//! `paraglide run`: say something (or type it), and the computer does it.
//! The mic is always listening: Silero VAD finds the end of each request (300 ms of silence) ->
//! local Whisper -> fast-path rules, else the screenshot agent -> risk check -> portal input.
//! Move the mouse to take over (a screen corner always stops it). Everything is logged locally (see `Log`).

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use silero_vad_crs::SileroVad;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::llm::parse_point;
use crate::stt::{wav_bytes, Local};
use crate::llm::{Client, Coords, Spec};
use crate::memory::{reward_for, Episode, Memory};
use crate::understand::Understood;
use crate::desktop::{named_keysym, state_dir, Click as ClickKind, Desktop};

const RATE: usize = 16_000;
const CHUNK: usize = 512; // Silero's 32 ms window
const END_SILENCE_MS: u32 = 300; // question 3: no request was cut off at 300 ms
const MIN_SPEECH_MS: u32 = 250; // shorter blips (coughs, clicks) are not requests
const MAX_SPEECH: usize = RATE * 15;
/// Quiet this long and the request is probably over: transcribe and understand it now, while the
/// VAD waits out the rest of END_SILENCE_MS. If no more speech comes, that transcript is final.
const SETTLE_MS: u32 = 64;
const PARTIAL_EVERY: usize = 16; // chunks (~0.5 s): transcribe what has been said so far
/// Words that start a new command, so "open chrome and search for x" splits but "salt and pepper" doesn't.
/// What Whisper tends to invent from noise or silence.
const MAX_TURNS: usize = 15;
const MAX_COMMANDS: usize = 6; // per turn
const MAX_TIME: Duration = Duration::from_secs(180);
const MAX_EDGE: u32 = 1280;
const RISKY_WORDS: &[&str] = &[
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
fn quoted(s: &str) -> Option<String> {
    let a = s.find('"')?;
    let b = s[a + 1..].find('"')?;
    Some(s[a + 1..a + 1 + b].to_string())
}

/// Strip the leading command word and the quotes around the rest: `type "hi"` / `type hi` -> `hi`.
/// Quotes inside stay: `done Click "Log in" to sign in` keeps the whole sentence.
fn rest(line: &str) -> String {
    let r = line.split_once(' ').map_or("", |(_, r)| r).trim();
    match r.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(inner) if !inner.contains('"') => inner.to_string(),
        _ => r.to_string(),
    }
}

fn scroll_steps(words: &[&str]) -> Option<i32> {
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

/// Requests that need no model: matched as a whole (so "type a message to Sam saying hi" still goes
/// to the model), they run in about a millisecond. `last_scroll` lets "again" and "a little more"
/// repeat a recent scroll.
fn instant(said: &str, last_scroll: Option<i32>) -> Option<Vec<String>> {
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
fn google_url(q: &str) -> String {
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

fn keysyms(combo: &str) -> Option<Vec<i32>> {
    combo.split('+').map(named_keysym).collect()
}

enum Target {
    Url(String),
    App(String), // desktop file id for gtk-launch; on Windows the Start menu shortcut's path
}

/// Open a URL or start an app, without waiting for it.
fn launch(t: &Target) -> Result<()> {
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
fn apps() -> &'static [(String, String)] {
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
fn default_browser() -> Option<(String, String)> {
    None
}

/// Installed apps as (desktop file id, lowercase name), read once.
#[cfg(target_os = "linux")]
fn apps() -> &'static [(String, String)] {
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
fn default_browser() -> Option<(String, String)> {
    let out = Command::new("xdg-settings").args(["get", "default-web-browser"]).output().ok()?;
    let id = String::from_utf8_lossy(&out.stdout).trim().trim_end_matches(".desktop").to_string();
    apps().iter().find(|(i, _)| *i == id).cloned()
}

/// "github dot com" / "youtube.com" -> a URL; "browser" -> the default browser; otherwise an
/// installed app whose name or id matches (a partial name match picks the shortest name).
fn open_target(what: &str) -> Option<Target> {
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

/// Keyword list, plus the model's own RISKY flag.
fn is_risky(cmd: &Cmd, flagged: bool) -> bool {
    let text = match cmd {
        Cmd::Click { label, .. } => label.to_lowercase(),
        Cmd::Type(t) => t.to_lowercase(),
        Cmd::Press(k) => k.to_lowercase(),
        _ => String::new(),
    };
    flagged || RISKY_WORDS.iter().any(|w| text.contains(w))
}

enum Event {
    Typed(String),
    /// What has been said so far in utterance `id`, while it is still going. `settled`: sent as a
    /// silence begins (SETTLE_MS in), so it likely holds the whole request.
    Partial { id: u64, audio: Vec<f32>, settled: bool },
    /// A whole utterance cut out by the VAD. `ended` is when the speech stopped (before the silence wait).
    Spoken { id: u64, audio: Vec<f32>, ended: Instant },
    /// An utterance already transcribed while another request was running (it interrupts it).
    Heard { id: u64, text: String, raw: String, audio: Vec<f32>, ended: Instant, stt: Duration },
}

/// Always-open mic: pw-record -> Silero VAD in 32 ms chunks -> one `Event::Spoken` per utterance.
/// The mic never closes, so a Bluetooth headset never sleeps and the first word is never lost.
struct Listener(Option<Child>, Arc<AtomicBool>);

impl Listener {
    /// Has the mic delivered any real sound yet? (A missing or muted mic sends silence or exact zeros.)
    fn hears_signal(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }

    fn start(tx: UnboundedSender<Event>) -> Result<Self> {
        // For tests: PARAGLIDE_MIC_WAV=file.wav plays a 16 kHz mono recording in real time instead of the mic.
        let cmd = match std::env::var("PARAGLIDE_MIC_WAV") {
            Ok(wav) => Some(Command::new("ffmpeg").args(["-loglevel", "error", "-re", "-i", &wav, "-af", "apad=pad_dur=3", "-f", "s16le", "-ar", "16000", "-ac", "1", "-"]).stdout(Stdio::piped()).spawn()?),
            #[cfg(target_os = "linux")]
            Err(_) => Some(
                Command::new("pw-record")
                    .args(["--raw", "--rate", "16000", "--channels", "1", "--format", "s16", "-"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .context("pw-record (PipeWire) is needed for the microphone")?,
            ),
            #[cfg(windows)]
            Err(_) => None,
        };
        let (child, mut out): (Option<Child>, Box<dyn Read + Send>) = match cmd {
            Some(mut c) => {
                let o = c.stdout.take().unwrap();
                (Some(c), Box::new(o))
            }
            #[cfg(windows)]
            None => (None, Box::new(crate::windows::mic()?)),
            #[cfg(not(windows))]
            None => unreachable!(),
        };
        let signal = Arc::new(AtomicBool::new(false));
        let sig = signal.clone();
        std::thread::spawn(move || {
            let mut vad = match SileroVad::new() {
                Ok(v) => v,
                Err(e) => return eprintln!("voice detection failed to start: {e:?}"),
            };
            let (mut bytes, mut buf) = (Vec::new(), [0u8; 4096]);
            let mut before: VecDeque<Vec<f32>> = VecDeque::new(); // the 320 ms before speech starts
            let mut utterance: Vec<f32> = Vec::new();
            let (mut speaking, mut speech_ms, mut quiet_ms, mut id, mut chunks) = (false, 0u32, 0u32, 0u64, 0usize);
            let mut settled = false;
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
                while bytes.len() >= CHUNK * 2 {
                    let chunk: Vec<f32> =
                        bytes.drain(..CHUNK * 2).collect::<Vec<u8>>().chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
                    if chunk.iter().any(|s| s.abs() > 0.002) {
                        sig.store(true, Ordering::Relaxed); // above about -54 dBFS: a live mic
                    }
                    // Deaf while it speaks (its own voice), and with push-to-talk while the key is up.
                    let deaf = SPEAKING.load(Ordering::Relaxed)
                        || (crate::settings::PTT.load(Ordering::Relaxed) && !crate::settings::HELD.load(Ordering::Relaxed));
                    let chunk = if deaf { vec![0.0; chunk.len()] } else { chunk };
                    let Ok(p) = vad.forward_chunk(&chunk) else { continue };
                    if !speaking {
                        before.push_back(chunk);
                        if before.len() > 10 {
                            before.pop_front();
                        }
                        if p > 0.5 {
                            (speaking, speech_ms, quiet_ms, chunks, settled) = (true, 32, 0, 0, false);
                            id += 1;
                            utterance = before.drain(..).flatten().collect();
                        }
                        continue;
                    }
                    utterance.extend_from_slice(&chunk);
                    chunks += 1;
                    if chunks % PARTIAL_EVERY == 0 && speech_ms >= 300 && quiet_ms == 0 {
                        let _ = tx.send(Event::Partial { id, audio: utterance.clone(), settled: false });
                    }
                    if p > 0.5 {
                        (speech_ms, quiet_ms, settled) = (speech_ms + 32, 0, false);
                    } else if p < 0.35 {
                        quiet_ms += 32;
                    }
                    if !settled && quiet_ms >= SETTLE_MS && quiet_ms < END_SILENCE_MS && speech_ms >= 300 {
                        settled = true;
                        let _ = tx.send(Event::Partial { id, audio: utterance.clone(), settled: true });
                    }
                    if quiet_ms >= END_SILENCE_MS || utterance.len() >= MAX_SPEECH {
                        speaking = false;
                        let audio = std::mem::take(&mut utterance);
                        if speech_ms >= MIN_SPEECH_MS {
                            let ended = Instant::now() - Duration::from_millis(quiet_ms as u64);
                            if tx.send(Event::Spoken { id, audio, ended }).is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
        Ok(Self(child, signal))
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(c) = &mut self.0 {
            let _ = c.kill();
        }
    }
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// Everything that happens, for tracking and improving Paraglide: one folder per session under
/// ~/.local/state/paraglide/logs/<unix time>/ with events.jsonl plus each request's audio (NNN.wav)
/// and screenshots (NNN-turnT.jpg). It holds what you said and what was on screen, so it stays on
/// this machine and never goes in git.
/// The window (`ui`), when there is one: it receives every logged event, and sends typed requests.
// ponytail: process-wide, one session per process; pass handles if there are ever two.
pub static UI: std::sync::OnceLock<std::sync::mpsc::Sender<Value>> = std::sync::OnceLock::new();
static TYPED: std::sync::OnceLock<UnboundedSender<Event>> = std::sync::OnceLock::new();
/// The app window is up (it fills the screen). The agent minimizes it before looking at or acting
/// on the desktop; the window sets this again when it gets focus.
/// True while Paraglide speaks a reply: the mic hears silence then, so its own voice is not a request.
static SPEAKING: AtomicBool = AtomicBool::new(false);

/// Speak a reply aloud, on this computer, when PARAGLIDE_SPEAK=1. Linux: spd-say or espeak-ng;
/// Windows: the built-in speech synthesizer.
fn speak(text: &str) {
    if !crate::settings::speak() || text.trim().is_empty() {
        return;
    }
    let text = text.to_string();
    std::thread::spawn(move || {
        SPEAKING.store(true, Ordering::Relaxed);
        #[cfg(target_os = "linux")]
        let r = Command::new("spd-say").args(["--wait", "--", &text]).status().or_else(|_| Command::new("espeak-ng").arg("--").arg(&text).status());
        #[cfg(windows)]
        let r = {
            use std::os::windows::process::CommandExt;
            Command::new("powershell")
                .args(["-NoProfile", "-Command", "Add-Type -AssemblyName System.Speech; (New-Object System.Speech.Synthesis.SpeechSynthesizer).Speak($env:PARAGLIDE_SAY)"])
                .env("PARAGLIDE_SAY", &text) // the text never becomes part of the script
                .creation_flags(0x0800_0000) // no console window
                .status()
        };
        if r.is_err() {
            eprintln!("  (spoken replies need spd-say or espeak-ng)");
        }
        std::thread::sleep(Duration::from_millis(300)); // the room's echo
        SPEAKING.store(false, Ordering::Relaxed);
    });
}

pub static WINDOW_UP: AtomicBool = AtomicBool::new(false);

/// A point the planner gave, in the desktop's own coordinates, kept on screen.
fn screen_point(d: &Desktop, coords: Coords, size: (u32, u32), (x, y): (f64, f64)) -> (f64, f64) {
    let (lw, lh) = (d.logical.0 as f64, d.logical.1 as f64);
    let (px, py) = match coords {
        Coords::Pixels => (x * lw / size.0 as f64, y * lh / size.1 as f64),
        Coords::Norm1000 => (x / 1000.0 * lw, y / 1000.0 * lh),
    };
    (px.clamp(0.0, lw - 1.0), py.clamp(0.0, lh - 1.0))
}

/// In the window, Paraglide's own pointer glides to the spot it is about to click (about 0.2 s,
/// easing out), so you can follow what it does.
// ponytail: single monitor; desktop coordinates are taken as the window system's.
async fn glide_to(x: f64, y: f64, label: &str, click: bool) {
    static AT: std::sync::Mutex<Option<(f64, f64)>> = std::sync::Mutex::new(None);
    if UI.get().is_none() {
        return;
    }
    let from = AT.lock().unwrap().replace((x, y)).unwrap_or((x - 60.0, y - 90.0));
    const FRAMES: u32 = 13;
    for i in 1..=FRAMES {
        let t = 1.0 - (1.0 - i as f64 / FRAMES as f64).powi(3);
        ui_send(json!({"event": "__cursor", "x": from.0 + (x - from.0) * t, "y": from.1 + (y - from.1) * t, "label": label, "click": click && i == FRAMES}));
        tokio::time::sleep(std::time::Duration::from_millis(16)).await;
    }
}

pub fn ui_send(v: Value) {
    if let Some(tx) = UI.get() {
        let _ = tx.send(v);
    }
}

/// A request typed in the window (also "y"/"n" for a confirmation).
pub fn send_typed(text: String) {
    if let Some(tx) = TYPED.get() {
        let _ = tx.send(Event::Typed(text));
    }
}

struct Log {
    dir: PathBuf,
    file: File,
}

impl Log {
    fn new() -> Result<Self> {
        let dir = state_dir().join("logs").join((unix_ms() / 1000).to_string());
        std::fs::create_dir_all(&dir)?;
        let file = File::options().create(true).append(true).open(dir.join("events.jsonl"))?;
        Ok(Self { dir, file })
    }

    fn event(&self, req: u32, event: &str, mut data: Value) {
        data["t_ms"] = json!(unix_ms());
        data["req"] = json!(req);
        data["event"] = json!(event);
        let _ = (&self.file).write_all(format!("{data}\n").as_bytes());
        ui_send(data);
    }

    /// Save a file next to events.jsonl and return its name for the event.
    fn save(&self, name: String, bytes: &[u8]) -> String {
        if let Err(e) = std::fs::write(self.dir.join(&name), bytes) {
            eprintln!("log: {name}: {e}");
        }
        name
    }
}

/// Newest frame, downscaled to a long edge of 1280 px, as JPEG. Returns (jpeg, width, height).
fn screenshot(d: &Desktop) -> Result<(Vec<u8>, u32, u32)> {
    let (w, h, rgba) = {
        let latest = d.latest.lock().unwrap();
        let f = latest.as_ref().context("no screen frame yet")?;
        (f.width, f.height, f.to_rgba())
    };
    let img = image::RgbaImage::from_raw(w, h, rgba).context("frame size")?;
    let s = (MAX_EDGE as f64 / w.max(h) as f64).min(1.0);
    let (sw, sh) = ((w as f64 * s).round() as u32, (h as f64 * s).round() as u32);
    let small = image::DynamicImage::ImageRgba8(img).resize_exact(sw, sh, image::imageops::FilterType::Triangle).to_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&small)?;
    Ok((jpeg, sw, sh))
}

/// Guide mode: point and explain, never act.
fn guide_prompt(coords: Coords, w: u32, h: u32) -> String {
    let space = match coords {
        Coords::Pixels => format!("X Y are pixel coordinates in the {w}x{h} screenshot, origin top-left"),
        Coords::Norm1000 => "X Y are on a 0-1000 grid: 0 0 is the top-left corner, 1000 1000 the bottom-right".into(),
    };
    format!(
        "You show the user how to do something on their computer. You never click or type: you point, and they do it. \
You get their question and a screenshot of their screen now. Reply with exactly these two lines and nothing else:\n\
point X Y \"label\"   (the one element they should use first; label = its visible text or name; {space})\n\
done \"how to do it\"   (one or two short, plain sentences, starting from the element you point at)\n\
If what they need isn't on screen, point at where to start (a menu, a settings button, the search box) and say what comes \
after. Ignore Paraglide's dark bar at the top of the screen and its orange pointer."
    )
}

fn system_prompt(coords: Coords, w: u32, h: u32, browser: &str) -> String {
    let space = match coords {
        Coords::Pixels => format!("X Y are pixel coordinates in the {w}x{h} screenshot, origin top-left"),
        Coords::Norm1000 => "X Y are on a 0-1000 grid: 0 0 is the top-left corner, 1000 1000 the bottom-right".into(),
    };
    format!(
        "You control a Linux desktop (GNOME) for the user. You get their request, what was already done, \
and a screenshot of the screen now. Reply with commands, one per line, and nothing else:\n\
click X Y \"label\"   (click the centre of an element; label = its visible text or name; {space})\n\
double X Y \"label\" | rightclick X Y \"label\"   (double-click; right-click for a context menu)\n\
drag X1 Y1 X2 Y2    (press at the first point, release at the second: sliders, moving files or windows)\n\
wait MS             (let a slow app catch up, 50-5000)\n\
type \"text\"        (type into the focused field)\n\
press KEY           (a key or combo: enter, tab, escape, ctrl+l, alt+left, super)\n\
scroll down N | scroll up N   (N = mouse-wheel steps, 1-10)\n\
open \"App name or website\"\n\
done \"short summary\"   (only when the screenshot shows the request is complete)\n\
Rules:\n\
- Look before acting: act only on what this screenshot shows. If the app you need is not in front, open or switch to it first. \
Never type into a terminal unless the user asked for it. Ignore Paraglide's dark bar at the top of the screen and its orange \
pointer: that is you.\n\
- The request was spoken, and speech-to-text mishears names: when no element matches a name, go by their own words and pick \
the element on screen that sounds closest (\"open spot a fly\" with Spotify on screen means Spotify), before searching or scrolling.\n\
- The web browser here is {browser}. To find information, type the search words (not a website address) into the browser's \
address bar and press enter: the results page usually shows the answer. Go to a website only when the user names it.\n\
- Write only the steps you can take on this screen. After a click that opens or changes something, stop: you will get a new screenshot.\n\
- If your steps are sure to finish the request (going to a website, a search, scrolling, opening an app), \
end the same reply with done: don't wait for another screenshot. Otherwise stop after the step and check the next screenshot.\n\
- If \"Already done\" or the screen shows the request is complete, reply done. If the user asked a question, put the answer in done. \
Do not repeat steps that did not work; try another way.\n\
- End a line with RISKY if it sends, deletes, buys, posts, runs a terminal command or cannot be undone. Never type passwords."
    )
}

struct Ctx<'a> {
    d: &'a Desktop,
    live: bool,
    events: &'a mut UnboundedReceiver<Event>,
    stt: &'a Local,
    log: &'a Log,
    req: u32,
    browser: String,
    /// Events that arrived while a request was running; they are handled next, in order.
    pending: VecDeque<Event>,
    /// The utterance whose finished clauses are running now: its own partials don't interrupt.
    utt: u64,
    /// What was learned in earlier sessions, and this request's steps and model turns so far.
    memory: Memory,
    steps: Vec<String>,
    turns: u32,
    session: String,
    /// The request being handled (for the messaging check), and the one before (context for understanding).
    request: String,
    /// The last few requests and what came of them, oldest first: what "it", "there" and
    /// "book on Chrome" refer to.
    recent: VecDeque<String>,
    /// The last scroll (wheel steps, down positive) and when, for "again" / "a little more".
    last_scroll: Option<(i32, Instant)>,
    /// Showing them how (guide mode): only pointing and explaining, never acting.
    guide: bool,
    /// A background check of the last "done": (episode id, request, Jev's answer).
    check: Option<(u64, String, tokio::task::JoinHandle<Result<(bool, Duration)>>)>,
    /// Speech heard while a request runs, already being understood, oldest first.
    ahead: Vec<Ahead>,
    /// You ticked "don't ask again this session": risky steps run without asking until restart.
    allow_all: bool,
}

/// An utterance heard while a request ran, understood right away so it is ready when its turn comes.
struct Ahead {
    id: u64,
    task: Option<tokio::task::JoinHandle<Result<Understood>>>,
    understood: Option<Understood>,
    /// Its "stop" or correction already ended a request.
    acted: bool,
}

/// Words that make Enter or a Send button deliver a message to someone.
const MESSAGING: &[&str] = &["chat", "message", "send", "reply", "email", "mail", "dm", "text", "tweet", "post", "comment", "tell", "ping"];

/// In a request to message someone, Enter or clicking Send sends it: ask first.
fn sends_message(request: &str, cmd: &Cmd) -> bool {
    let req = crate::memory::words(request);
    let about = req.iter().any(|w| MESSAGING.contains(&w.as_str()));
    let sends = match cmd {
        Cmd::Press(k) => k.to_lowercase().contains("enter"),
        Cmd::Click { label, .. } => label.to_lowercase().contains("send"),
        _ => false,
    };
    about && sends
}

impl Ctx<'_> {
    /// Apply the background done-check if it has finished (or wait for it when `wait`).
    async fn apply_check(&mut self, wait: bool) {
        let Some((_, _, h)) = &self.check else { return };
        if !wait && !h.is_finished() {
            return;
        }
        let (id, request, h) = self.check.take().unwrap();
        let verdict = match tokio::time::timeout(Duration::from_secs(5), h).await {
            Ok(Ok(Ok(v))) => v,
            _ => return,
        };
        self.log.event(self.req, "done_check", json!({"for": request, "done": verdict.0, "ms": ms(verdict.1)}));
        if !verdict.0 {
            println!("  check: the screen may not show {request:?} done (not counted as a success)");
            self.memory.rescore(id, 0.0, "jev: screen does not show it done");
        }
    }

    /// Whisper, then drop what it invents from noise. Returns (kept text, raw text, time).
    fn hear(&self, audio: &[f32]) -> Result<(String, String, Duration)> {
        let (raw, dt) = self.stt.transcribe(audio)?;
        // Whisper's own noise markers ("[BLANK_AUDIO]", "(wind)") have no words; the model judges the rest.
        let noise = !raw.chars().any(char::is_alphanumeric) || (raw.trim().starts_with(['[', '(']) && raw.trim().ends_with([']', ')']));
        Ok((if noise { String::new() } else { raw.clone() }, raw, dt))
    }

    fn context(&self) -> Option<String> {
        (!self.recent.is_empty()).then(|| self.recent.iter().map(|r| format!("- {r}")).collect::<Vec<_>>().join("\n"))
    }

    /// Speech or typing while a request runs waits its turn. New speech is transcribed and
    /// understood at once, so it is ready when its turn comes (and `stop_asked` can see a "stop").
    fn intake(&mut self, client: &Client, event: Event) {
        match event {
            Event::Spoken { id, audio, ended } if id != self.utt => match self.hear(&audio) {
                Ok((text, raw, stt)) if !text.is_empty() => {
                    let running = format!("- \"{}\": still running", self.request);
                    let prev = Some(self.context().map_or(running.clone(), |c| format!("{c}\n{running}")));
                    let (c, t, b) = (client.clone(), text.clone(), self.browser.clone());
                    let task = Some(tokio::spawn(crate::understand::understand(c, t, b, prev)));
                    self.ahead.push(Ahead { id, task, understood: None, acted: false });
                    self.pending.push_back(Event::Heard { id, text, raw, audio, ended, stt });
                }
                Ok((_, raw, _)) => self.log.event(self.req, "ignored_noise", json!({"raw": raw})),
                Err(_) => {}
            },
            Event::Typed(t) if t.trim().is_empty() => {}
            other => self.pending.push_back(other),
        }
    }

    /// Did something said since this request started ask to stop it, or correct it? Then whatever
    /// was said before that is dropped too: the stop or correction comes next.
    async fn stop_asked(&mut self) -> bool {
        let mut by = None;
        for a in &mut self.ahead {
            if let Some(h) = a.task.as_mut().filter(|h| h.is_finished()) {
                a.understood = h.await.ok().and_then(Result::ok);
                a.task = None;
            }
            if !a.acted && a.understood.as_ref().is_some_and(|u| u.stop || u.instead) {
                a.acted = true;
                by = Some(a.id);
                break;
            }
        }
        let Some(by) = by else { return false };
        let before: Vec<u64> = self.ahead.iter().take_while(|a| a.id != by).map(|a| a.id).collect();
        self.ahead.retain(|a| !before.contains(&a.id));
        self.pending.retain(|e| !matches!(e, Event::Heard { id, .. } if before.contains(id)));
        true
    }

    /// Sleep, still taking in speech; true when it asks to stop what is running.
    async fn pause(&mut self, client: &Client, wait: Duration) -> bool {
        let t = Instant::now();
        while t.elapsed() < wait {
            tokio::time::sleep(Duration::from_millis(50).min(wait.saturating_sub(t.elapsed()))).await;
            while let Ok(ev) = self.events.try_recv() {
                self.intake(client, ev);
            }
            if self.stop_asked().await {
                return true;
            }
        }
        false
    }

    /// Wait for a yes: typed y/yes, or spoken yes/yeah/do it/go ahead.
    async fn confirm(&mut self) -> bool {
        println!("    Do it? Say \"yes\" or type y. Anything else skips.");
        let answer = match self.events.recv().await {
            Some(Event::Typed(t)) => t,
            Some(Event::Spoken { audio, .. }) => self.hear(&audio).map(|h| h.0).unwrap_or_default(),
            Some(Event::Heard { text, .. }) => text,
            Some(Event::Partial { .. }) => return self.confirm_again().await,
            None => String::new(),
        };
        let a = answer.to_lowercase();
        let a = a.trim().trim_end_matches(['.', '!']);
        if a == "always" {
            println!("    allowed, and won't ask again this session");
            self.allow_all = true;
            self.log.event(self.req, "allow_all", json!({}));
            return true;
        }
        let ok = ["y", "yes", "yeah", "yep", "do it", "confirm", "go ahead"]
            .iter()
            .any(|w| a == *w || a.starts_with(&format!("{w} ")) || a.starts_with(&format!("{w},")));
        println!("    {answer:?} -> {}", if ok { "yes" } else { "skipped" });
        ok
    }

    /// A partial transcript is not an answer: keep waiting for the whole one.
    fn confirm_again(&mut self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + '_>> {
        Box::pin(self.confirm())
    }

    /// Risk check, then run one command (or print it in dry-run), and log it.
    /// `size` is the screenshot the coordinates refer to.
    /// Live, with the app window up: minimize it so screenshots, clicks and keys reach the desktop.
    /// You took over: a screen corner always stops it; moving the mouse yourself (or Esc twice on
    /// Windows) stops a live run.
    fn taken_over(&self) -> bool {
        self.d.in_corner() || (self.live && self.d.user_took_over())
    }

    async fn make_room(&self) {
        if self.live && WINDOW_UP.swap(false, Ordering::Relaxed) {
            ui_send(json!({"event": "__hide"}));
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    async fn act(&mut self, line: &str, cmd: &Cmd, flagged: bool, coords: Coords, size: (u32, u32), t0: Instant) -> Result<bool> {
        if self.guide && !matches!(cmd, Cmd::Point { .. } | Cmd::Done(_)) {
            println!("    guide mode: shows, never acts: skipped {cmd:?}");
            return Ok(false);
        }
        let risky = is_risky(cmd, flagged) || sends_message(&self.request, cmd);
        let mut confirmed = Value::Null;
        if risky {
            println!("  ! risky: {cmd:?}{}", if flagged { " (flagged by the model)" } else { "" });
            if self.live && self.allow_all {
                println!("    allowed: you said don't ask again this session");
                confirmed = json!(true);
            } else if self.live {
                let wait = crate::settings::countdown();
                self.log.event(self.req, "ask", json!({"line": line, "cmd": format!("{cmd:?}"), "countdown_s": wait}));
                // With a countdown set (Settings), the step goes ahead unless you skip it in time.
                let ok = match wait {
                    0 => self.confirm().await,
                    n => tokio::time::timeout(Duration::from_secs(n), self.confirm()).await.unwrap_or_else(|_| {
                        println!("    allowed: nobody cancelled within {n} s");
                        true
                    }),
                };
                confirmed = json!(ok);
            } else {
                println!("    dry-run: would ask before doing it");
            }
        }
        if self.live {
            self.make_room().await; // after an Allow/Skip, the window is back up
        }
        let result = if confirmed == json!(false) {
            Ok(false)
        } else if self.live {
            self.execute(cmd, coords, size).await.map(|_| true)
        } else {
            println!("    dry-run: {cmd:?}");
            Ok(true)
        };
        self.log.event(
            self.req,
            "action",
            json!({"line": line, "cmd": format!("{cmd:?}"), "risky": risky, "model_flagged": flagged, "confirmed": confirmed,
                   "live": self.live, "at_ms": t0.elapsed().as_millis() as u64,
                   "error": result.as_ref().err().map(|e| format!("{e:#}"))}),
        );
        result
    }

    async fn execute(&self, cmd: &Cmd, coords: Coords, size: (u32, u32)) -> Result<()> {
        let d = self.d;
        match cmd {
            Cmd::Click { x, y, label, how } => {
                let (px, py) = screen_point(d, coords, size, (*x, *y));
                glide_to(px, py, label, true).await;
                d.click(px, py, *how).await?;
            }
            Cmd::Drag { from, to } => {
                let (from, to) = (screen_point(d, coords, size, *from), screen_point(d, coords, size, *to));
                glide_to(from.0, from.1, "Drag", true).await;
                d.drag(from, to).await?;
            }
            Cmd::Wait(ms) => tokio::time::sleep(Duration::from_millis(*ms)).await,
            Cmd::Point { x, y, label } => {
                let (px, py) = screen_point(d, coords, size, (*x, *y));
                glide_to(px, py, label, false).await;
            }
            Cmd::Type(t) => d.type_text(t).await?,
            Cmd::Press(k) => d.press(&keysyms(k).with_context(|| format!("unknown key {k}"))?).await?,
            Cmd::Scroll(n) => d.scroll(*n).await?,
            Cmd::Open(what) => {
                launch(&open_target(what).with_context(|| format!("no app or website called {what:?}"))?)?;
            }
            Cmd::Search(q) => launch(&Target::Url(google_url(q)))?,
            Cmd::Done(_) | Cmd::Look(_) | Cmd::Show(_) => {}
        }
        Ok(())
    }
}

fn ms(d: Duration) -> String {
    format!("{} ms", d.as_millis())
}

/// The screenshot agent. Returns how it ended (for the log) and the model's summary if any.
async fn agent(cx: &mut Ctx<'_>, client: &Client, spec: &Spec, said: &str, t0: Instant) -> Result<(&'static str, String)> {
    let mut history: Vec<String> = Vec::new();
    let mut last_turn: Vec<String> = Vec::new();
    let turns = if cx.live { MAX_TURNS } else { 1 };
    for turn in 1..=turns {
        if t0.elapsed() > MAX_TIME {
            println!("  stopped: {} s limit", MAX_TIME.as_secs());
            return Ok(("time_limit", String::new()));
        }
        let (jpeg, w, h) = screenshot(cx.d)?;
        let shot = cx.log.save(format!("{:03}-turn{turn}.jpg", cx.req), &jpeg);
        let done_so_far = if history.is_empty() { String::new() } else { format!("\nAlready done:\n{}", history.join("\n")) };
        cx.turns = turn as u32;
        let earlier = cx.context().map_or(String::new(), |c| format!("\nTheir earlier requests (oldest first), for what this one leaves out:\n{c}"));
        let words = if cx.request.is_empty() || cx.request == said { String::new() } else { format!("\nTheir own words: \"{}\"", cx.request) };
        let user = format!("Request: {said}{words}{earlier}{done_so_far}{}", cx.memory.hints(said));
        let (tx, mut rx) = unbounded_channel();
        let t_turn = Instant::now();
        let system = if cx.guide { guide_prompt(spec.coords, w, h) } else { system_prompt(spec.coords, w, h, &cx.browser) };
        let stream = client.chat_stream(spec, &system, &user, Some(&jpeg), Some(tx));
        let exec = async {
            let (mut n, mut summary, mut stopped, mut interrupted, mut this_turn) = (0, None, false, false, Vec::new());
            enum Next {
                Line(String),
                Event(Event),
                Tick,
                End,
            }
            loop {
                let next = tokio::select! {
                    l = rx.recv() => l.map_or(Next::End, Next::Line),
                    Some(ev) = cx.events.recv() => Next::Event(ev),
                    _ = tokio::time::sleep(Duration::from_millis(100)) => Next::Tick,
                };
                let line = match next {
                    Next::End => break,
                    Next::Event(ev) => {
                        cx.intake(client, ev);
                        continue;
                    }
                    Next::Tick => {
                        if cx.stop_asked().await {
                            interrupted = true;
                            break;
                        }
                        continue;
                    }
                    Next::Line(l) => l,
                };
                let line = line.trim().to_string();
                if line.is_empty() {
                    continue;
                }
                let Some((cmd, flagged)) = parse_line(&line) else {
                    println!("  ? not a command: {line}");
                    continue;
                };
                if let Cmd::Done(s) = &cmd {
                    println!("  done: {s}   (+{} since you finished)", ms(t0.elapsed()));
                    summary = Some(s.clone());
                    break;
                }
                if n == MAX_COMMANDS {
                    println!("  stopped: {MAX_COMMANDS} commands per turn");
                    break;
                }
                if cx.taken_over() {
                    stopped = true;
                    break;
                }
                println!("  turn {turn} -> {line}   (+{})", ms(t0.elapsed()));
                this_turn.push(line.clone());
                match cx.act(&line, &cmd, flagged, spec.coords, (w, h), t0).await {
                    Ok(true) => {
                        cx.steps.push(line.clone());
                        history.push(line);
                    }
                    Ok(false) => {}
                    Err(e) => println!("    failed: {e:#}"),
                }
                n += 1;
            }
            (n, summary, stopped, interrupted, this_turn)
        };
        let (streamed, (n, summary, stopped, interrupted, this_turn)) = tokio::join!(stream, exec);
        let s = streamed?;
        println!("  turn {turn}: planner first line {} · reply {}", ms(s.first_line), ms(t_turn.elapsed()));
        cx.log.event(
            cx.req,
            "turn",
            json!({"turn": turn, "planner": spec.label(), "screenshot": shot, "size": [w, h], "prompt": user, "reply": s.text,
                   "first_token_ms": s.first_token.as_millis() as u64, "first_line_ms": s.first_line.as_millis() as u64,
                   "reply_ms": t_turn.elapsed().as_millis() as u64}),
        );
        if stopped {
            println!("  STOPPED: you took over (moved the mouse, a screen corner, or Esc twice)");
            return Ok(("kill_switch", String::new()));
        }
        if interrupted {
            println!("  stopped: you said stop or corrected it");
            return Ok(("interrupted", String::new()));
        }
        if let Some(s) = summary {
            return Ok(("done", s));
        }
        if !cx.live {
            return Ok(("dry_run", String::new()));
        }
        if n == 0 {
            return Ok(("no_commands", String::new()));
        }
        let no_coords = |v: &Vec<String>| v.iter().map(|s| crate::memory::strip_coords(s)).collect::<Vec<_>>();
        if no_coords(&this_turn) == no_coords(&last_turn) {
            println!("  stopped: the same steps again, they are not working");
            return Ok(("repeating", String::new()));
        }
        last_turn = this_turn;
        // Let the screen react: wait until frames stop coming for 400 ms (pages load at their own
        // pace), at most 3 s. The corner and new requests still stop us.
        let (t, mut frames, mut still) = (Instant::now(), *cx.d.frames.lock().unwrap(), Instant::now());
        while t.elapsed() < Duration::from_secs(3) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if cx.taken_over() {
                println!("  STOPPED: you took over (moved the mouse, a screen corner, or Esc twice)");
                return Ok(("kill_switch", String::new()));
            }
            while let Ok(ev) = cx.events.try_recv() {
                cx.intake(client, ev);
            }
            if cx.stop_asked().await {
                println!("  stopped: you said stop or corrected it");
                return Ok(("interrupted", String::new()));
            }
            let f = *cx.d.frames.lock().unwrap();
            if f != frames {
                (frames, still) = (f, Instant::now());
            } else if t.elapsed() >= Duration::from_millis(300) && still.elapsed() >= Duration::from_millis(400) {
                break;
            }
        }
    }
    println!("  stopped: {turns} turns without done");
    Ok(("turn_limit", String::new()))
}

/// The last 4 requests before `req` in a session log, as `Ctx::context` writes them.
fn ends_before(events: &[Value], req: u64) -> Vec<String> {
    let ends: Vec<String> = events
        .iter()
        .filter(|e| e["event"] == "end" && e["req"].as_u64().is_some_and(|r| r < req))
        .map(|e| {
            let s = e["summary"].as_str().unwrap_or_default();
            let steps: Vec<&str> = e["steps"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
            let outcome = if s.is_empty() { steps.join("; ") } else { s.to_string() };
            format!("- \"{}\": {}{}", e["request"].as_str().unwrap_or_default(), e["how"].as_str().unwrap_or_default(), if outcome.is_empty() { String::new() } else { format!(" ({outcome})") })
        })
        .collect();
    ends[ends.len().saturating_sub(4)..].to_vec()
}

/// `agent-replay SESSION REQ [--planner vendor:model]`: ask the screen agent again for a logged
/// request's first turn, on its saved screenshot, with today's prompt. For checking prompt fixes.
pub async fn agent_replay(args: &[String]) -> Result<()> {
    let [session, req, ..] = args else { bail!("usage: agent-replay SESSION REQ [--planner vendor:model]") };
    let req: u64 = req.parse()?;
    let planner = args.iter().position(|a| a == "--planner").and_then(|i| args.get(i + 1)).map_or("openrouter:google/gemini-3.5-flash-lite", String::as_str);
    let dir = state_dir().join("logs").join(session);
    let events: Vec<Value> = std::fs::read_to_string(dir.join("events.jsonl"))?.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let at = |ev: &str| events.iter().find(|e| e["req"] == req && e["event"] == ev);
    let goal = at("understood")
        .and_then(|e| e["reply"].as_str())
        .and_then(|r| crate::understand::parse(r).cmds.into_iter().find_map(|(c, _)| if let Cmd::Look(g) = c { Some(g) } else { None }));
    // --understand: ask the understanding model again (today's prompt) instead of using the logged goal.
    let goal = if args.iter().any(|a| a == "--understand") {
        let heard = at("heard").and_then(|e| e["text"].as_str()).unwrap_or_default().to_string();
        let ctx = (!ends_before(&events, req).is_empty()).then(|| ends_before(&events, req).join("\n"));
        let u = crate::understand::understand(Client::new()?, heard, default_browser().map_or("unknown".into(), |(_, n)| n), ctx).await?;
        println!("understood: {}", u.raw.replace('\n', " / "));
        u.cmds.into_iter().find_map(|(c, _)| if let Cmd::Look(g) = c { Some(g) } else { None })
    } else {
        goal
    };
    let said = goal.or_else(|| at("heard").and_then(|e| e["text"].as_str()).map(str::to_string)).context("no such request in that session")?;
    let earlier = ends_before(&events, req).join("\n");
    let earlier = if earlier.is_empty() { earlier } else { format!("\nTheir earlier requests (oldest first), for what this one leaves out:\n{earlier}") };
    let jpeg = std::fs::read(dir.join(format!("{req:03}-turn1.jpg"))).context("no screenshot for that request (only screen-agent requests have one)")?;
    let img = image::load_from_memory(&jpeg)?;
    let spec = Spec::parse(planner)?;
    let browser = default_browser().map_or("unknown".into(), |(_, name)| name);
    let heard = at("heard").and_then(|e| e["text"].as_str()).unwrap_or_default();
    let words = if heard.is_empty() || heard == said { String::new() } else { format!("\nTheir own words: \"{heard}\"") };
    // --show "question": guide mode on this screenshot instead.
    let show = args.iter().position(|a| a == "--show").and_then(|i| args.get(i + 1));
    let user = match show {
        Some(q) => format!("Request: {q}"),
        None => format!("Request: {said}{words}{earlier}"),
    };
    println!("{user}\n---");
    let system = if show.is_some() { guide_prompt(spec.coords, img.width(), img.height()) } else { system_prompt(spec.coords, img.width(), img.height(), &browser) };
    let reply = Client::new()?.chat(&spec, &system, &user, Some(&jpeg)).await?;
    println!("{}\n({} ms)", reply.text.trim(), reply.latency.as_millis());
    Ok(())
}

pub async fn run(args: &[String]) -> Result<()> {
    let mut live = false;
    let mut planner = "openrouter:google/gemini-3.5-flash-lite".to_string();
    let mut whisper = "small".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--live" => live = true,
            "--planner" => {
                planner = args.get(i + 1).context("--planner vendor:model")?.clone();
                i += 1;
            }
            "--whisper" => {
                whisper = args.get(i + 1).context("--whisper base|small")?.clone();
                i += 1;
            }
            a => bail!("unknown argument {a}; usage: run [--live] [--planner vendor:model] [--whisper base|small]"),
        }
        i += 1;
    }
    let spec = Spec::parse(&planner)?;

    whisper_rs::install_logging_hooks(); // keep whisper.cpp's logs out of the terminal
    anyhow::ensure!(Path::new(&format!("models/ggml-{whisper}.bin")).exists(), "missing models/ggml-{whisper}.bin (see README)");
    let (mut stt, t) = Local::load(&whisper)?;
    // Names Whisper otherwise mishears ("DeepSeq", "deep-sick"), and a warm-up so the first request isn't slow.
    stt.prompt = Some("Open Chrome. Search for the latest DeepSeek model. Go to GitHub dot com. Open Brave. Scroll down. Press enter.".into());
    stt.transcribe(&vec![0.0; RATE])?;
    println!("speech-to-text: local whisper {whisper} ({}), loaded in {}", if cfg!(feature = "gpu") { "GPU" } else { "CPU" }, ms(t));
    let d = Desktop::start().await?;
    d.wait_frame(Duration::from_secs(5)).await?;
    let client = Client::new()?;
    let t = Instant::now();
    if let Err(e) = client.chat(&spec, "Reply with OK.", "ping", None).await {
        println!("planner warm-up failed: {e:#}");
    }
    println!("planner: {} ({:?} coordinates), connection warmed in {}", spec.label(), spec.coords, ms(t.elapsed()));
    let log = Log::new()?;
    println!("log: {}", log.dir.display());
    log.event(
        0,
        "session",
        json!({"planner": spec.label(), "understand": crate::understand::MODEL, "coords": format!("{:?}", spec.coords), "whisper": whisper, "gpu": cfg!(feature = "gpu"),
               "live": live, "screen": [d.logical.0, d.logical.1], "end_silence_ms": END_SILENCE_MS, "version": env!("CARGO_PKG_VERSION")}),
    );
    crate::settings::LIVE.store(live, Ordering::Relaxed);
    crate::settings::init();
    ui_send(crate::settings::snapshot());

    let (tx, mut events) = unbounded_channel();
    let _ = TYPED.set(tx.clone());
    let listener = Listener::start(tx.clone())?;
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(Event::Typed(line)).is_err() {
                break;
            }
        }
    });
    // Mic check: a Bluetooth headset sends zeros for ~1.5 s while it wakes, so allow 3 s.
    #[cfg(windows)]
    let mic = "default microphone".to_string();
    #[cfg(target_os = "linux")]
    let mic = Command::new("pactl").arg("get-default-source").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    let t = Instant::now();
    while !listener.hears_signal() && t.elapsed() < Duration::from_secs(3) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mic_ok = listener.hears_signal();
    if mic_ok {
        println!("mic: ok ({mic})");
    } else {
        println!("mic: SILENT ({mic}). Check the input device in Settings > Sound, or that the mic isn't muted. Typing still works.");
    }
    log.event(0, "mic", json!({"source": mic, "signal": mic_ok}));
    match *d.cursor.lock().unwrap() {
        Some((x, y)) => println!("kill switch armed: pointer seen at {x},{y}"),
        None => println!("kill switch: pointer not seen yet (it shows up once the mouse moves)"),
    }
    println!(
        "{}. To stop it, move the mouse (or into a screen corner).",
        if live { "LIVE: commands really run" } else { "DRY-RUN: nothing is clicked (add --live to act)" }
    );

    let browser = default_browser().map_or("unknown".into(), |(_, name)| name);
    println!("default browser: {browser}");
    let memory = Memory::load()?;
    let wins = memory.episodes.iter().filter(|e| e.reward > 0.0).count();
    println!("memory: {} past requests ({wins} worked) in {}", memory.episodes.len(), crate::memory::path().display());
    let session = log.dir.file_name().map_or(String::new(), |n| n.to_string_lossy().to_string());
    let mut cx = Ctx {
        d: &d,
        live,
        events: &mut events,
        stt: &stt,
        log: &log,
        req: 0,
        browser,
        pending: VecDeque::new(),
        utt: 0,
        memory,
        steps: Vec::new(),
        turns: 0,
        session,
        request: String::new(),
        recent: VecDeque::new(),
        last_scroll: None,
        guide: false,
        check: None,
        ahead: Vec::new(),
        allow_all: false,
    };
    // While you talk, the newest transcript is understood in the background (one call at a time),
    // so the answer is usually ready when you stop. Commands that two understandings in a row agree
    // on, with more coming after them, run before you finish.
    let mut talk = Talk::default();
    // An unfinished sentence ("Search for...") waits here to be joined with what you say next.
    let mut held: Option<(String, Instant)> = None;
    println!("\nlistening: just speak, or type a command (q quits)");
    loop {
        let event = match cx.pending.pop_front() {
            Some(e) => e,
            None => match cx.events.recv().await {
                Some(e) => e,
                None => break,
            },
        };
        match event {
            Event::Typed(line) => {
                let line = line.trim().to_string();
                if matches!(line.as_str(), "q" | "quit" | "exit") {
                    cx.apply_check(true).await;
                    break;
                }
                if line.is_empty() {
                    continue;
                }
                cx.req += 1;
                log.event(cx.req, "typed", json!({"text": line}));
                handle(&mut cx, &client, &spec, &line, None, Instant::now()).await;
            }
            Event::Partial { id, audio, settled } => {
                // Only the newest partial matters; skip this one if more of the utterance is waiting.
                while let Ok(e) = cx.events.try_recv() {
                    cx.pending.push_back(e);
                }
                if cx.pending.iter().any(|e| matches!(e, Event::Partial { id: i, .. } | Event::Spoken { id: i, .. } if *i == id)) {
                    continue;
                }
                let (heard, raw, dt) = cx.hear(&audio)?;
                println!("  ... {heard}   ({} of speech, transcribed in {}{})", ms(Duration::from_secs_f64(audio.len() as f64 / RATE as f64)), ms(dt), if settled { ", silence began" } else { "" });
                log.event(cx.req, "partial", json!({"utterance": id, "text": heard, "audio_s": audio.len() as f64 / RATE as f64, "stt_ms": dt.as_millis() as u64, "settled": settled}));
                if id != talk.utt {
                    talk = Talk { utt: id, ..Default::default() };
                }
                if heard.is_empty() {
                    continue;
                }
                // Understand what will be compared at the end: a held start plus this.
                let text = joined(&held, &heard);
                if settled {
                    talk.settled = Some((audio.len(), heard, raw));
                    // Likely the whole request: understand it now, replacing an older guess.
                    if talk.task.as_ref().is_some_and(|(t, _)| !same_text(t, &text)) {
                        talk.task.take().unwrap().1.abort();
                    }
                }
                // A background understanding finished: run what it is sure of.
                if talk.task.as_ref().is_some_and(|(_, h)| h.is_finished()) {
                    let (t, h) = talk.task.take().unwrap();
                    if let Ok(Ok(u)) = h.await {
                        let lines: Vec<String> = u.cmds.iter().map(|(c, _)| format!("{c:?}")).collect();
                        while !u.wait && !u.ignore && talk.ran.len() + 1 < u.cmds.len() && talk.prev.get(talk.ran.len()) == lines.get(talk.ran.len()) {
                            let (cmd, flagged) = u.cmds[talk.ran.len()].clone();
                            if flagged || matches!(cmd, Cmd::Look(_)) {
                                break;
                            }
                            talk.ran.push(lines[talk.ran.len()].clone());
                            cx.req += 1;
                            cx.utt = id;
                            println!("  -> running while you talk: {cmd:?}");
                            log.event(cx.req, "early", json!({"utterance": id, "cmd": format!("{cmd:?}"), "partial": t}));
                            if let Err(e) = cx.act(&step_line(&cmd), &cmd, false, spec.coords, (1, 1), Instant::now()).await {
                                println!("    failed: {e:#}");
                            }
                        }
                        talk.prev = lines;
                        talk.done = Some((t, u));
                    }
                }
                if talk.task.is_none() && talk.done.as_ref().is_none_or(|(t, _)| !same_text(t, &text)) {
                    let (c, t, b, l) = (client.clone(), text.clone(), cx.browser.clone(), cx.context());
                    talk.task = Some((text.clone(), tokio::spawn(crate::understand::understand(c, t, b, l))));
                }
            }
            Event::Spoken { id, audio, ended } => {
                // Transcribed when the silence began and nothing said since: that text is final.
                let since = RATE * (END_SILENCE_MS - SETTLE_MS + 64) as usize / 1000;
                let reuse = talk.settled.take().filter(|(n, ..)| talk.utt == id && audio.len().saturating_sub(*n) <= since);
                let (text, raw, stt) = match reuse {
                    Some((_, text, raw)) => (text, raw, Duration::ZERO),
                    None => cx.hear(&audio)?,
                };
                cx.pending.push_front(Event::Heard { id, text, raw, audio, ended, stt });
            }
            Event::Heard { id, text: heard, raw, audio, ended, stt: dt } => {
                cx.req += 1;
                let waited = ended.elapsed().saturating_sub(dt);
                let talked = std::mem::take(&mut talk);
                cx.utt = 0;
                let wav = log.save(format!("{:03}.wav", cx.req), &wav_bytes(&audio)?);
                log.event(
                    cx.req,
                    "heard",
                    json!({"utterance": id, "text": heard, "raw": raw, "audio": wav, "audio_s": audio.len() as f64 / RATE as f64,
                           "end_of_speech_wait_ms": waited.as_millis() as u64, "stt_ms": dt.as_millis() as u64, "ran_while_talking": talked.ran.len()}),
                );
                if heard.is_empty() {
                    println!("  (ignored noise: {raw:?})");
                    continue;
                }
                let said = joined(&held, &heard);
                held = None;
                let ahead = cx.ahead.iter().position(|a| a.id == id).map(|p| cx.ahead.remove(p));
                // Worked before with position-free steps: replay it, no model call to wait for.
                if talked.ran.is_empty() && cx.memory.replay(&said).is_some() && !(live && cx.memory.rephrase_of_last(&said, unix_ms())) {
                    println!("  heard: {said:?}   (end of speech +{} · speech-to-text {})", ms(waited), ms(dt));
                    handle(&mut cx, &client, &spec, &said, None, ended).await;
                    println!("\nlistening: just speak, or type a command (q quits)");
                    continue;
                }
                // The understanding of what you said: ready from while you talked (or while the last
                // request ran) if the words match.
                let t_u = Instant::now();
                let ready = match (talked.utt == id, talked.task, talked.done, ahead) {
                    (_, _, _, Some(a)) if said == heard => match (a.understood, a.task) {
                        (Some(u), _) => Some(u),
                        (None, Some(h)) => h.await.ok().and_then(Result::ok),
                        _ => None,
                    },
                    (true, Some((t, h)), _, _) if same_text(&t, &said) => h.await.ok().and_then(Result::ok),
                    (true, _, Some((t, u)), _) if same_text(&t, &said) => Some(u),
                    _ => None,
                };
                let early = ready.is_some();
                let u = match ready {
                    Some(u) => u,
                    None => match crate::understand::understand(client.clone(), said.clone(), cx.browser.clone(), cx.context()).await {
                        Ok(u) => u,
                        Err(e) => {
                            println!("  could not understand it: {e:#}");
                            log.event(cx.req, "error", json!({"error": format!("{e:#}")}));
                            continue;
                        }
                    },
                };
                log.event(cx.req, "understood", json!({"text": said, "reply": u.raw, "wait_ms": t_u.elapsed().as_millis() as u64, "ready_while_talking": early}));
                if u.stop {
                    println!("  stop: {said:?}");
                    log.event(cx.req, "stopped", json!({"text": said}));
                    continue;
                }
                if u.wait {
                    println!("  ... waiting for the rest: {said:?}");
                    log.event(cx.req, "held", json!({"text": said}));
                    held = Some((said, Instant::now()));
                    continue;
                }
                // Skip what already ran while you talked.
                let mut u = u;
                let skip = u.cmds.iter().zip(&talked.ran).take_while(|((c, _), r)| format!("{c:?}") == **r).count();
                u.cmds.drain(..skip);
                if skip > 0 && u.cmds.is_empty() {
                    continue;
                }
                println!("  heard: {said:?}   (end of speech +{} · speech-to-text {} · understood +{}{})", ms(waited), ms(dt), ms(t_u.elapsed()), if early { ", while you talked" } else { "" });
                handle(&mut cx, &client, &spec, &said, Some(u), ended).await;
                println!("\nlistening: just speak, or type a command (q quits)");
            }
        }
    }
    Ok(())
}

/// Run commands in order; `look` hands over to the screenshot agent. Returns (looked, (how, summary)).
async fn run_cmds(cx: &mut Ctx<'_>, client: &Client, spec: &Spec, cmds: Vec<(Cmd, bool)>, t0: Instant) -> (bool, (&'static str, String)) {
    let n = cmds.len();
    for (i, (cmd, flagged)) in cmds.into_iter().enumerate() {
        if let Cmd::Look(goal) | Cmd::Show(goal) = &cmd {
            cx.guide = matches!(cmd, Cmd::Show(_));
            println!("  screenshot agent{}: {goal:?}", if cx.guide { " (guide: shows, never acts)" } else { "" });
            let r = agent(cx, client, spec, goal, t0).await.unwrap_or_else(|e| {
                println!("  error: {e:#}");
                cx.log.event(cx.req, "error", json!({"error": format!("{e:#}")}));
                ("error", String::new())
            });
            return (true, r);
        }
        let line = step_line(&cmd);
        match cx.act(&line, &cmd, flagged, spec.coords, (1, 1), t0).await {
            Ok(true) => cx.steps.push(step_line(&cmd)),
            Ok(false) => {}
            Err(e) => {
                println!("    failed: {e:#}");
                return (false, ("error", String::new()));
            }
        }
        // Let each step land before the next; a page or app that is opening needs longer.
        if i + 1 < n {
            let slow = matches!(cmd, Cmd::Open(_) | Cmd::Search(_)) || matches!(&cmd, Cmd::Press(k) if k.contains("enter"));
            if cx.pause(client, Duration::from_millis(if slow { 1500 } else { 150 })).await {
                println!("  stopped: you said stop or corrected it");
                return (false, ("interrupted", String::new()));
            }
        }
    }
    (false, ("done", String::new()))
}

/// A command as a planner line, for memory and replay.
fn step_line(cmd: &Cmd) -> String {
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

/// Same words, ignoring case and punctuation.
fn same_text(a: &str, b: &str) -> bool {
    crate::memory::words(a) == crate::memory::words(b)
}

/// The utterance in progress: its background understanding, the last finished one, and what ran early.
#[derive(Default)]
struct Talk {
    utt: u64,
    /// The transcript taken as the silence began: (audio length, text, raw).
    settled: Option<(usize, String, String)>,
    task: Option<(String, tokio::task::JoinHandle<Result<Understood>>)>,
    done: Option<(String, Understood)>,
    prev: Vec<String>,
    ran: Vec<String>,
}

/// An unfinished sentence held from just before ("search for...") joined with what came next.
fn joined(held: &Option<(String, Instant)>, heard: &str) -> String {
    match held {
        Some((before, at)) if at.elapsed() < Duration::from_secs(8) => format!("{} {heard}", before.trim_end_matches(['.', ',', '…'])),
        _ => heard.to_string(),
    }
}

/// Run one request and log how it ended: replayed from memory, or understood (given, or asked
/// for now) into direct commands, handing over to the screenshot agent at `look`.
async fn handle(cx: &mut Ctx<'_>, client: &Client, spec: &Spec, said: &str, understood: Option<Understood>, t0: Instant) {
    (cx.steps, cx.turns, cx.request) = (Vec::new(), 0, said.to_string());
    cx.live = crate::settings::LIVE.load(Ordering::Relaxed); // the panel can switch it
    cx.apply_check(false).await;
    if cx.d.in_corner() {
        println!("  mouse is in a corner (kill switch): move it away first");
        cx.log.event(cx.req, "end", json!({"request": said, "how": "kill_switch_already_on"}));
        return;
    }
    cx.d.arm();
    let quick = instant(said, cx.last_scroll.filter(|(_, at)| at.elapsed() < Duration::from_secs(15)).map(|(n, _)| n));
    let replay = quick.clone().or_else(|| cx.memory.replay(said).filter(|_| !(cx.live && cx.memory.rephrase_of_last(said, unix_ms()))));
    let u = match (&replay, understood) {
        (Some(_), _) => Understood::default(),
        (None, Some(u)) => u,
        (None, None) => match crate::understand::understand(client.clone(), said.to_string(), cx.browser.clone(), cx.context()).await {
            Ok(u) => {
                cx.log.event(cx.req, "understood", json!({"text": said, "reply": u.raw, "wait_ms": t0.elapsed().as_millis() as u64}));
                u
            }
            Err(e) => {
                println!("  could not understand it: {e:#}");
                cx.log.event(cx.req, "error", json!({"error": format!("{e:#}")}));
                return;
            }
        },
    };
    // "That's wrong" / "perfect" is a verdict on the previous request, not a command.
    if let Some(r) = u.feedback {
        if let Some(req) = cx.memory.rescore_last(r, "said") {
            println!("  noted: {req:?} {}", if r > 0.0 { "worked" } else { "did not work" });
            cx.log.event(cx.req, "feedback", json!({"for": req, "reward": r}));
        }
        return;
    }
    if u.ignore || u.wait || (replay.is_none() && u.cmds.is_empty()) {
        println!("  (not a request: {said:?})");
        cx.log.event(cx.req, "ignored", json!({"text": said}));
        return;
    }
    // Saying the same thing again right after it "finished" means it didn't work.
    if cx.live && cx.memory.rephrase_of_last(said, unix_ms()) {
        if let Some(req) = cx.memory.rescore_last(-1.0, "rephrased") {
            println!("  learned: the last attempt at {req:?} did not work");
            cx.log.event(cx.req, "feedback", json!({"for": req, "reward": -1.0, "why": "rephrased"}));
        }
    }
    cx.make_room().await;
    let (route, (how, summary)) = if let Some(steps) = replay {
        // An instant command, or it worked last time with position-free steps: no model at all.
        let route = if quick.is_some() { "instant" } else { "learned" };
        println!("  {route} (no model) -> {}   (+{})", steps.join(" / "), ms(t0.elapsed()));
        let cmds: Vec<(Cmd, bool)> = steps.iter().filter_map(|s| parse_line(s)).collect();
        if let Some(n) = cmds.iter().rev().find_map(|(c, _)| if let Cmd::Scroll(n) = c { Some(*n) } else { None }) {
            cx.last_scroll = Some((n, Instant::now()));
        }
        (route, run_cmds(cx, client, spec, cmds, t0).await.1)
    } else {
        println!("  understood -> {}   (+{})", u.cmds.iter().map(|(c, _)| format!("{c:?}")).collect::<Vec<_>>().join(" / "), ms(t0.elapsed()));
        let (looked, r) = run_cmds(cx, client, spec, u.cmds, t0).await;
        let guided = std::mem::take(&mut cx.guide);
        (if guided { "guide" } else if looked { "agent" } else { "direct" }, r)
    };
    println!("  total {}", ms(t0.elapsed()));
    let total_ms = t0.elapsed().as_millis() as u64;
    cx.log.event(cx.req, "end", json!({"request": said, "route": route, "how": how, "summary": summary, "total_ms": total_ms, "steps": cx.steps}));
    speak(&summary);
    // Only live runs teach anything (in dry-run nothing happened on screen).
    let outcome = if summary.is_empty() { cx.steps.join("; ") } else { summary.clone() };
    cx.recent.push_back(format!("\"{said}\": {how}{}", if outcome.is_empty() { String::new() } else { format!(" ({outcome})") }));
    if cx.recent.len() > 4 {
        cx.recent.pop_front();
    }
    if cx.live {
        let id = unix_ms();
        // A second look at the screen, in the background: a wrong "done" must not teach the loop.
        if how == "done" && route == "agent" {
            if let Ok((jpeg, _, _)) = screenshot(cx.d) {
                let (client, request, summary) = (client.clone(), said.to_string(), summary.clone());
                let h = tokio::spawn(async move { crate::verify::verify_done(&client, "jev", &request, &summary, &jpeg).await });
                cx.check = Some((id, said.to_string(), h));
            }
        }
        cx.memory.record(Episode {
            id,
            request: said.to_string(),
            route: route.into(),
            how: how.into(),
            steps: cx.steps.clone(),
            turns: cx.turns,
            total_ms,
            reward: reward_for(how),
            session: cx.session.clone(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_planner_lines() {
        assert_eq!(parse_line("click 120 45 \"Search\""), Some((Cmd::Click { x: 120.0, y: 45.0, label: "Search".into(), how: ClickKind::Left }, false)));
        assert_eq!(parse_line("- click 500 20 \"Send\" RISKY"), Some((Cmd::Click { x: 500.0, y: 20.0, label: "Send".into(), how: ClickKind::Left }, true)));
        assert_eq!(parse_line("type \"cats\""), Some((Cmd::Type("cats".into()), false)));
        assert_eq!(parse_line("press ctrl+l"), Some((Cmd::Press("ctrl+l".into()), false)));
        assert_eq!(parse_line("scroll up 3"), Some((Cmd::Scroll(-3), false)));
        assert_eq!(parse_line("done \"searched\""), Some((Cmd::Done("searched".into()), false)));
        assert_eq!(parse_line("I will now click"), None);
    }

    #[test]
    fn rest_keeps_whole_answers() {
        assert_eq!(rest("type \"hi there\""), "hi there");
        assert_eq!(rest("type hi"), "hi");
        assert_eq!(rest("done Click \"Model Recommender\" at the bottom."), "Click \"Model Recommender\" at the bottom.");
        assert_eq!(rest("done \"Log in\" to open the login page."), "\"Log in\" to open the login page.");
        assert_eq!(rest("open \"Brave\" "), "Brave");
    }

    #[test]
    fn instant_commands() {
        let i = |s: &str| instant(s, Some(6));
        assert_eq!(i("Scroll down."), Some(vec!["scroll down 5".into()]));
        assert_eq!(i("scroll up a bit"), Some(vec!["scroll up 2".into()]));
        assert_eq!(i("A little more."), Some(vec!["scroll down 3".into()]));
        assert_eq!(instant("again", None), None); // nothing to repeat
        assert_eq!(i("Next tab"), Some(vec!["press ctrl+tab".into()]));
        assert_eq!(i("press control t"), Some(vec!["press ctrl+t".into()]));
        assert_eq!(i("Type Hello World."), Some(vec!["type \"Hello World\"".into()]));
        assert_eq!(i("google rust traits"), Some(vec!["search \"rust traits\"".into()]));
        // Whole-phrase only: anything more goes to the model.
        assert_eq!(i("type a message to Sam saying I'll be late"), None);
        assert_eq!(i("scroll down to the comments"), None);
        assert_eq!(i("close all of the vs code windows"), None);
        for lines in [i("zoom in"), i("next song"), i("scroll down 3")] {
            assert!(lines.unwrap().iter().all(|l| parse_line(l).is_some()));
        }
    }

    #[test]
    fn commands_and_urls() {
        assert_eq!(parse_line("scroll down 300"), Some((Cmd::Scroll(15), false)));
        assert_eq!(parse_line("search \"latest deepseek model\""), Some((Cmd::Search("latest deepseek model".into()), false)));
        assert_eq!(parse_line("look \"play lo-fi music\" RISKY"), Some((Cmd::Look("play lo-fi music".into()), true)));
        assert_eq!(google_url("c++ news"), "https://www.google.com/search?q=c%2B%2B+news");
        // A Linux desktop file id; Windows names apps by their Start menu shortcut.
        #[cfg(target_os = "linux")]
        assert!(matches!(open_target("google-chrome"), Some(Target::App(_))) || open_target("google chrome").is_none());
        let u = crate::understand::parse("open \"https://www.youtube.com\"\nlook \"play lo-fi\"");
        assert_eq!(u.cmds.len(), 2);
        assert!(crate::understand::parse("wait").wait && crate::understand::parse("bad").feedback == Some(-1.0));
    }

    #[test]
    fn risk_check() {
        assert!(is_risky(&Cmd::Click { x: 0.0, y: 0.0, label: "Send".into(), how: ClickKind::Left }, false));
        assert!(is_risky(&Cmd::Press("shift+delete".into()), false));
        assert!(sends_message("Chat with Sam", &Cmd::Press("enter".into())));
        assert!(!sends_message("go to google.com", &Cmd::Press("enter".into())));
        assert!(is_risky(&Cmd::Scroll(1), true));
        assert!(!is_risky(&Cmd::Click { x: 0.0, y: 0.0, label: "Search".into(), how: ClickKind::Left }, false));
        assert_eq!(parse_line("double 10 20 \"report.pdf\""), Some((Cmd::Click { x: 10.0, y: 20.0, label: "report.pdf".into(), how: ClickKind::Double }, false)));
        assert_eq!(parse_line("drag 1 2 300 400"), Some((Cmd::Drag { from: (1.0, 2.0), to: (300.0, 400.0) }, false)));
        assert_eq!(parse_line("wait 300ms"), Some((Cmd::Wait(300), false)));
        assert_eq!(parse_line(&step_line(&Cmd::Click { x: 5.0, y: 6.0, label: "File".into(), how: ClickKind::Right })).map(|c| c.0), Some(Cmd::Click { x: 5.0, y: 6.0, label: "File".into(), how: ClickKind::Right }));
    }
}

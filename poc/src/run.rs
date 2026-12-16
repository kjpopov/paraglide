//! `poc run`: say something (or type it), and the computer does it.
//! The mic is always listening: Silero VAD finds the end of each request (300 ms of silence) ->
//! local Whisper -> fast-path rules, else the screenshot agent -> risk check -> portal input.
//! Move the mouse into a screen corner to stop. Everything is logged locally (see `Log`).

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use ashpd::desktop::screencast::CursorMode;
use serde_json::{json, Value};
use silero_vad_crs::SileroVad;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

use crate::accuracy::parse_point;
use crate::latency::{wav_bytes, Local};
use crate::llm::{Client, Coords, Spec};
use crate::memory::{feedback, reward_for, Episode, Memory};
use crate::portal::{named_keysym, state_dir, Desktop};

const RATE: usize = 16_000;
const CHUNK: usize = 512; // Silero's 32 ms window
const END_SILENCE_MS: u32 = 300; // question 3: no request was cut off at 300 ms
const MIN_SPEECH_MS: u32 = 250; // shorter blips (coughs, clicks) are not requests
const MAX_SPEECH: usize = RATE * 15;
const PARTIAL_EVERY: usize = 16; // chunks (~0.5 s): transcribe what has been said so far
/// Words that start a new command, so "open chrome and search for x" splits but "salt and pepper" doesn't.
const VERBS: &[&str] = &["open", "launch", "start", "search", "google", "look", "go", "click", "type", "press", "scroll", "close", "find", "play", "show", "switch"];
/// What Whisper tends to invent from noise or silence.
const HALLUCINATIONS: &[&str] = &["thank you", "thanks for watching", "thank you for watching", "you", "bye", "subtitles by"];
const MAX_TURNS: usize = 5;
const MAX_COMMANDS: usize = 6; // per turn
const MAX_TIME: Duration = Duration::from_secs(60);
const MAX_EDGE: u32 = 1280;
const RISKY_WORDS: &[&str] = &[
    "send", "delete", "remove", "erase", "move to trash", "pay", "purchase", "buy", "checkout", "place order",
    "submit", "post", "publish", "transfer", "uninstall", "format", "shut down", "shutdown", "reboot", "restart",
    "sudo", "rm ", "password", "sign out", "log out", "close all", "quit",
];

#[derive(Debug, Clone, PartialEq)]
enum Cmd {
    /// x, y in the planner's coordinate space for the screenshot it saw.
    Click { x: f64, y: f64, label: String },
    Type(String),
    Press(String),
    Scroll(i32),
    Open(String),
    Done(String),
}

/// Text between the first pair of double quotes, if any.
fn quoted(s: &str) -> Option<String> {
    let a = s.find('"')?;
    let b = s[a + 1..].find('"')?;
    Some(s[a + 1..a + 1 + b].to_string())
}

/// Strip the leading command word and any quotes: `type "hi"` / `type hi` -> `hi`.
fn rest(line: &str) -> String {
    quoted(line).unwrap_or_else(|| line.split_once(' ').map_or("", |(_, r)| r).trim().to_string())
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

/// Spoken scrolling: "scroll a bit", "let's go a bit down", "a little bit more", "scroll up 3".
fn spoken_scroll(lower: &str) -> Option<i32> {
    let w: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let has = |x: &str| w.contains(&x);
    let more_only = matches!(w.join(" ").as_str(), "more" | "a bit more" | "a little more" | "a little bit more" | "bit more" | "keep going" | "more down" | "further");
    let scrollish = has("scroll") || more_only || (w.len() <= 6 && (has("down") || has("up")) && ["bit", "little", "more", "go", "page", "further"].iter().any(|x| has(x)));
    if !scrollish {
        return None;
    }
    let dir = if has("up") { -1 } else { 1 };
    let n = w.iter().find_map(|x| x.parse::<i32>().ok()).unwrap_or(if has("bit") || has("little") { 3 } else { 5 });
    Some(dir * n.clamp(1, 15))
}

/// Questions go straight to a search: "what is the latest deepseek model", "latest X", "how to Y".
/// Not questions about the screen ("what is this", "what's on my screen").
fn question_search(lower: &str) -> Option<String> {
    let w: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric() && c != '\'').filter(|w| !w.is_empty()).collect();
    let first = *w.first()?;
    let asks = matches!(first, "what" | "what's" | "whats" | "who" | "who's" | "when" | "where" | "which" | "why" | "latest")
        || (first == "how" && w.get(1).is_some_and(|n| matches!(*n, "to" | "much" | "many" | "old" | "big" | "long" | "do" | "does")));
    let about_screen = w.iter().any(|x| matches!(*x, "this" | "here" | "screen" | "page" | "my" | "these" | "that"));
    (asks && !about_screen && w.len() >= 3).then(|| search_url(&format!("search for {}", w.join(" ")))).flatten()
}

/// Words a sentence doesn't end on: if a transcript stops here, you paused mid-request.
const DANGLING: &[&str] = &[
    "to", "for", "and", "the", "a", "an", "of", "with", "in", "on", "at", "or", "but", "then", "my", "your", "is", "are",
    "want", "like", "so", "because", "about", "from", "into", "some", "can", "could",
];

/// "Search for...", "For this model, I want you to", "Yeah, and..." are not finished requests.
fn incomplete(text: &str) -> bool {
    let t = text.trim();
    let last = t.split_whitespace().last().unwrap_or("").trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    t.ends_with("...") || t.ends_with('…') || t.ends_with(',') || DANGLING.contains(&last.as_str())
}

/// One line of the planner's reply. Returns the command and the model's own RISKY flag.
fn parse_line(line: &str) -> Option<(Cmd, bool)> {
    let line = line.trim().trim_start_matches(['-', '*', '`', ' ']).trim_end_matches('`').trim();
    let risky = line.to_lowercase().ends_with("risky");
    let line = if risky { line[..line.len() - 5].trim() } else { line };
    let lower = line.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    let cmd = match *words.first()? {
        "click" => {
            let label = quoted(line).unwrap_or_default();
            let (x, y) = parse_point(line.split('"').next().unwrap_or(line))?;
            Cmd::Click { x, y, label }
        }
        "type" => Cmd::Type(rest(line)),
        "press" => Cmd::Press(words.get(1)?.to_string()),
        "scroll" => Cmd::Scroll(scroll_steps(&words)?),
        "open" => Cmd::Open(rest(line)),
        "done" => Cmd::Done(rest(line)),
        _ => return None,
    };
    Some((cmd, risky))
}

/// "search for X", "google X", "look up X", also after "open the browser and ...": a Google
/// results page, which usually shows the answer without visiting any site.
fn search_url(said: &str) -> Option<String> {
    let s = said.trim().trim_end_matches(['.', '!', '?', ',']).to_lowercase();
    let leads = ["open the browser and ", "open the web browser and ", "open browser and ", "open google and ", "go to google and "];
    let s = leads.iter().find_map(|l| s.strip_prefix(l)).unwrap_or(&s);
    let ways = ["search the web for ", "search google for ", "search for ", "google for ", "look up ", "search ", "google "];
    let q = ways.iter().find_map(|w| s.strip_prefix(w))?;
    let q = [" on google", " in the browser", " on the web", " online"].iter().fold(q, |q, t| q.strip_suffix(t).unwrap_or(q)).trim();
    if q.is_empty() {
        return None;
    }
    let enc: String = q
        .bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' => (b as char).to_string(),
            b' ' => "+".into(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    Some(format!("https://www.google.com/search?q={enc}"))
}

/// Split "open chrome and search for cats, then scroll down" into commands. A split happens only
/// at "and" / "then" followed by a command word. Every clause but the last is complete.
fn clauses(text: &str) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let norm = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
    let mut out = vec![Vec::new()];
    let mut i = 0;
    while i < words.len() {
        let w = norm(words[i]);
        let skip = match (w.as_str(), words.get(i + 1).map(|n| norm(n))) {
            ("and", Some(n)) if n == "then" && words.get(i + 2).is_some_and(|v| VERBS.contains(&norm(v).as_str())) => 2,
            ("and" | "then", Some(n)) if VERBS.contains(&n.as_str()) => 1,
            _ => 0,
        };
        if skip > 0 && !out.last().unwrap().is_empty() {
            out.push(Vec::new());
            i += skip;
            continue;
        }
        out.last_mut().unwrap().push(words[i]);
        i += 1;
    }
    out.into_iter()
        .map(|c| c.join(" ").trim().trim_end_matches(['.', ',', '!', '?']).to_string())
        .filter(|c| !c.is_empty())
        .collect()
}

fn same_words(a: &str, b: &str) -> bool {
    let n = |s: &str| s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ");
    n(a) == n(b)
}

/// Simple requests that need no model: search, open X, scroll up/down [N], type X, press KEY[+KEY].
fn fast_path(said: &str) -> Option<Cmd> {
    if let Some(url) = search_url(said) {
        return Some(Cmd::Open(url));
    }
    let said = said.trim().trim_end_matches(['.', '!', '?', ',']).trim();
    let said = said.strip_prefix("please ").or(said.strip_prefix("Please ")).unwrap_or(said);
    let lower = said.to_lowercase();
    if let Some(url) = question_search(&lower) {
        return Some(Cmd::Open(url));
    }
    if let Some(n) = spoken_scroll(&lower) {
        return Some(Cmd::Scroll(n));
    }
    let words: Vec<&str> = lower.split_whitespace().collect();
    // "go to github dot com": a website, opened directly (not "go to settings", which is in-app).
    for lead in ["go to ", "goto ", "visit ", "navigate to ", "open up "] {
        if let Some(site) = lower.strip_prefix(lead) {
            if let Some(Target::Url(_)) = open_target(site) {
                return Some(Cmd::Open(site.to_string()));
            }
        }
    }
    match *words.first()? {
        "open" | "launch" | "start" if words.len() > 1 => {
            let target = rest(said);
            open_target(&target).map(|_| Cmd::Open(target))
        }
        "type" if words.len() > 1 => Some(Cmd::Type(rest(said))),
        "press" if words.len() == 2 && keysyms(words[1]).is_some() => Some(Cmd::Press(words[1].to_string())),
        _ => None,
    }
}

fn keysyms(combo: &str) -> Option<Vec<i32>> {
    combo.split('+').map(named_keysym).collect()
}

enum Target {
    Url(String),
    App(String), // desktop file id for gtk-launch
}

/// Installed apps as (desktop file id, lowercase name), read once.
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
        return default_browser().map(|(id, _)| Target::App(id));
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
    /// What has been said so far in utterance `id`, while it is still going.
    Partial { id: u64, audio: Vec<f32> },
    /// A whole utterance cut out by the VAD. `ended` is when the speech stopped (before the silence wait).
    Spoken { id: u64, audio: Vec<f32>, ended: Instant },
    /// An utterance already transcribed while another request was running (it interrupts it).
    Heard { id: u64, text: String, raw: String, audio: Vec<f32>, ended: Instant, stt: Duration },
}

/// Always-open mic: pw-record -> Silero VAD in 32 ms chunks -> one `Event::Spoken` per utterance.
/// The mic never closes, so a Bluetooth headset never sleeps and the first word is never lost.
struct Listener(Child, Arc<AtomicBool>);

impl Listener {
    /// Has the mic delivered any real sound yet? (A missing or muted mic sends silence or exact zeros.)
    fn hears_signal(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }

    fn start(tx: UnboundedSender<Event>) -> Result<Self> {
        // For tests: POC_MIC_WAV=file.wav plays a 16 kHz mono recording in real time instead of the mic.
        let mut child = match std::env::var("POC_MIC_WAV") {
            Ok(wav) => Command::new("sh")
                .args(["-c", "ffmpeg -loglevel error -re -i \"$0\" -af apad=pad_dur=3 -f s16le -ar 16000 -ac 1 -", &wav])
                .stdout(Stdio::piped())
                .spawn()?,
            Err(_) => Command::new("pw-record")
                .args(["--raw", "--rate", "16000", "--channels", "1", "--format", "s16", "-"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("pw-record (PipeWire) is needed for the microphone")?,
        };
        let mut out = child.stdout.take().unwrap();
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
                    let Ok(p) = vad.forward_chunk(&chunk) else { continue };
                    if !speaking {
                        before.push_back(chunk);
                        if before.len() > 10 {
                            before.pop_front();
                        }
                        if p > 0.5 {
                            (speaking, speech_ms, quiet_ms, chunks) = (true, 32, 0, 0);
                            id += 1;
                            utterance = before.drain(..).flatten().collect();
                        }
                        continue;
                    }
                    utterance.extend_from_slice(&chunk);
                    chunks += 1;
                    if chunks % PARTIAL_EVERY == 0 && speech_ms >= 300 && quiet_ms == 0 {
                        let _ = tx.send(Event::Partial { id, audio: utterance.clone() });
                    }
                    if p > 0.5 {
                        (speech_ms, quiet_ms) = (speech_ms + 32, 0);
                    } else if p < 0.35 {
                        quiet_ms += 32;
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
        let _ = self.0.kill();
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

fn system_prompt(coords: Coords, w: u32, h: u32, browser: &str) -> String {
    let space = match coords {
        Coords::Pixels => format!("X Y are pixel coordinates in the {w}x{h} screenshot, origin top-left"),
        Coords::Norm1000 => "X Y are on a 0-1000 grid: 0 0 is the top-left corner, 1000 1000 the bottom-right".into(),
    };
    format!(
        "You control a Linux desktop (GNOME) for the user. You get their request, what was already done, \
and a screenshot of the screen now. Reply with commands, one per line, and nothing else:\n\
click X Y \"label\"   (click the centre of an element; label = its visible text or name; {space})\n\
type \"text\"        (type into the focused field)\n\
press KEY           (a key or combo: enter, tab, escape, ctrl+l, alt+left, super)\n\
scroll down N | scroll up N   (N = mouse-wheel steps, 1-10)\n\
open \"App name or website\"\n\
done \"short summary\"   (only when the screenshot shows the request is complete)\n\
Rules:\n\
- Look before acting: act only on what this screenshot shows. If the app you need is not in front, open or switch to it first. \
Never type into a terminal unless the user asked for it. Ignore the small window titled Paraglide: that is you.\n\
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
    /// The request being handled (for the messaging check).
    request: String,
    /// A background check of the last "done": (episode id, request, Jev's answer).
    check: Option<(u64, String, tokio::task::JoinHandle<Result<(bool, Duration)>>)>,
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
        let norm = raw.to_lowercase().trim_matches(|c: char| !c.is_alphanumeric()).to_string();
        // Noise and one-word fragments ("34.", "Breathe.") are not requests, unless it's a fast-path command.
        let noise = norm.is_empty() || HALLUCINATIONS.contains(&norm.as_str()) || (norm.split_whitespace().count() < 2 && fast_path(&raw).is_none() && feedback(&raw).is_none());
        Ok((if noise { String::new() } else { raw.clone() }, raw, dt))
    }

    /// New speech (not noise) or typing while a request runs replaces that request. More of the
    /// utterance being acted on (or the start of a new one) just waits its turn.
    fn interrupted_by(&mut self, event: Event) -> bool {
        match event {
            Event::Partial { .. } => {
                self.pending.push_back(event);
                false
            }
            Event::Spoken { id, .. } if id == self.utt => {
                self.pending.push_back(event);
                false
            }
            Event::Spoken { id, audio, ended } => match self.hear(&audio) {
                Ok((text, raw, stt)) if !text.is_empty() => {
                    self.pending.push_back(Event::Heard { id, text, raw, audio, ended, stt });
                    true
                }
                Ok((_, raw, _)) => {
                    self.log.event(self.req, "ignored_noise", json!({"raw": raw}));
                    false
                }
                Err(_) => false,
            },
            Event::Typed(t) if t.trim().is_empty() => false,
            other => {
                self.pending.push_back(other);
                true
            }
        }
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
    async fn act(&mut self, line: &str, cmd: &Cmd, flagged: bool, coords: Coords, size: (u32, u32), t0: Instant) -> Result<bool> {
        let risky = is_risky(cmd, flagged) || sends_message(&self.request, cmd);
        let mut confirmed = Value::Null;
        if risky {
            println!("  ! risky: {cmd:?}{}", if flagged { " (flagged by the model)" } else { "" });
            if self.live {
                self.log.event(self.req, "ask", json!({"line": line, "cmd": format!("{cmd:?}")}));
                let ok = self.confirm().await;
                confirmed = json!(ok);
            } else {
                println!("    dry-run: would ask before doing it");
            }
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
            Cmd::Click { x, y, .. } => {
                let (lw, lh) = (d.logical.0 as f64, d.logical.1 as f64);
                let (px, py) = match coords {
                    Coords::Pixels => (x * lw / size.0 as f64, y * lh / size.1 as f64),
                    Coords::Norm1000 => (x / 1000.0 * lw, y / 1000.0 * lh),
                };
                d.click(px.clamp(0.0, lw - 1.0), py.clamp(0.0, lh - 1.0)).await?;
            }
            Cmd::Type(t) => d.type_text(t).await?,
            Cmd::Press(k) => d.press(&keysyms(k).with_context(|| format!("unknown key {k}"))?).await?,
            Cmd::Scroll(n) => d.scroll(*n).await?,
            Cmd::Open(what) => {
                let mut c = match open_target(what).with_context(|| format!("no app or website called {what:?}"))? {
                    Target::Url(u) => Command::new("xdg-open").arg(u).spawn()?,
                    Target::App(id) => Command::new("gtk-launch").arg(id).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?,
                };
                std::thread::spawn(move || c.wait());
            }
            Cmd::Done(_) => {}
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
            println!("  stopped: 60 s limit");
            return Ok(("time_limit", String::new()));
        }
        let (jpeg, w, h) = screenshot(cx.d)?;
        let shot = cx.log.save(format!("{:03}-turn{turn}.jpg", cx.req), &jpeg);
        let done_so_far = if history.is_empty() { String::new() } else { format!("\nAlready done:\n{}", history.join("\n")) };
        cx.turns = turn as u32;
        let user = format!("Request: {said}{done_so_far}{}", cx.memory.hints(said));
        let (tx, mut rx) = unbounded_channel();
        let t_turn = Instant::now();
        let system = system_prompt(spec.coords, w, h, &cx.browser);
        let stream = client.chat_stream(spec, &system, &user, Some(&jpeg), Some(tx));
        let exec = async {
            let (mut n, mut summary, mut stopped, mut interrupted, mut this_turn) = (0, None, false, false, Vec::new());
            enum Next {
                Line(String),
                Event(Event),
                End,
            }
            loop {
                let next = tokio::select! {
                    l = rx.recv() => l.map_or(Next::End, Next::Line),
                    Some(ev) = cx.events.recv() => Next::Event(ev),
                };
                let line = match next {
                    Next::End => break,
                    Next::Event(ev) => {
                        if cx.interrupted_by(ev) {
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
                if cx.d.in_corner() {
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
            println!("  STOPPED: mouse in a screen corner");
            return Ok(("kill_switch", String::new()));
        }
        if interrupted {
            println!("  interrupted by a new request");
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
            if cx.d.in_corner() {
                println!("  STOPPED: mouse in a screen corner");
                return Ok(("kill_switch", String::new()));
            }
            if let Ok(ev) = cx.events.try_recv() {
                if cx.interrupted_by(ev) {
                    println!("  interrupted by a new request");
                    return Ok(("interrupted", String::new()));
                }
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
    anyhow::ensure!(Path::new(&format!("models/ggml-{whisper}.bin")).exists(), "missing poc/models/ggml-{whisper}.bin");
    let (mut stt, t) = Local::load(&whisper)?;
    // Names Whisper otherwise mishears ("DeepSeq", "deep-sick"), and a warm-up so the first request isn't slow.
    stt.prompt = Some("Open Chrome. Search for the latest DeepSeek model. Go to GitHub dot com. Open Brave. Scroll down. Press enter.".into());
    stt.transcribe(&vec![0.0; RATE])?;
    println!("speech-to-text: local whisper {whisper} ({}), loaded in {}", if cfg!(feature = "gpu") { "GPU" } else { "CPU" }, ms(t));
    let d = Desktop::open(CursorMode::METADATA).await.context("portal session (approve the GNOME dialog the first time)")?;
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
        json!({"planner": spec.label(), "coords": format!("{:?}", spec.coords), "whisper": whisper, "gpu": cfg!(feature = "gpu"),
               "live": live, "screen": [d.logical.0, d.logical.1], "end_silence_ms": END_SILENCE_MS, "version": env!("CARGO_PKG_VERSION")}),
    );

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
        "{}. Kill switch: move the mouse into any screen corner.",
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
        check: None,
    };
    // Streaming: clauses of the utterance in progress that already ran, and the last partial's clauses.
    let (mut utt, mut ran, mut last): (u64, usize, Vec<String>) = (0, 0, Vec::new());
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
                handle(&mut cx, &client, &spec, &line, Instant::now()).await;
            }
            Event::Partial { id, audio } => {
                // Only the newest partial matters; skip this one if more of the utterance is waiting.
                while let Ok(e) = cx.events.try_recv() {
                    cx.pending.push_back(e);
                }
                if cx.pending.iter().any(|e| matches!(e, Event::Partial { id: i, .. } | Event::Spoken { id: i, .. } if *i == id)) {
                    continue;
                }
                let (text, dt) = stt.transcribe(&audio)?;
                println!("  ... {text}   ({} of speech, transcribed in {})", ms(Duration::from_secs_f64(audio.len() as f64 / RATE as f64)), ms(dt));
                log.event(cx.req, "partial", json!({"utterance": id, "text": text, "audio_s": audio.len() as f64 / RATE as f64, "stt_ms": dt.as_millis() as u64}));
                if id != utt {
                    (utt, ran, last) = (id, 0, Vec::new());
                }
                // A clause runs while you keep talking once it is followed by another command and
                // two transcripts in a row agree on it.
                let now = clauses(&text);
                while ran + 1 < now.len() && last.get(ran).is_some_and(|c| same_words(c, &now[ran])) {
                    let clause = now[ran].clone();
                    ran += 1;
                    cx.req += 1;
                    println!("  -> running while you talk: {clause:?}");
                    log.event(cx.req, "clause", json!({"utterance": id, "text": clause, "while_speaking": true}));
                    cx.utt = id;
                    handle(&mut cx, &client, &spec, &clause, Instant::now()).await;
                }
                last = now;
            }
            Event::Spoken { id, audio, ended } => {
                let (text, raw, stt) = cx.hear(&audio)?;
                cx.pending.push_front(Event::Heard { id, text, raw, audio, ended, stt });
            }
            Event::Heard { id, text: heard, raw, audio, ended, stt: dt } => {
                cx.req += 1;
                let waited = ended.elapsed().saturating_sub(dt);
                let already = if id == utt { ran } else { 0 };
                (utt, ran, last, cx.utt) = (0, 0, Vec::new(), 0);
                let wav = log.save(format!("{:03}.wav", cx.req), &wav_bytes(&audio)?);
                log.event(
                    cx.req,
                    "heard",
                    json!({"utterance": id, "text": heard, "raw": raw, "audio": wav, "audio_s": audio.len() as f64 / RATE as f64,
                           "end_of_speech_wait_ms": waited.as_millis() as u64, "stt_ms": dt.as_millis() as u64, "clauses_already_run": already}),
                );
                // The clauses that already ran while you talked are skipped; the rest runs now.
                let said = if already > 0 { clauses(&raw).get(already..).map(|c| c.join(" and ")).unwrap_or_default() } else { heard };
                if said.is_empty() {
                    if already == 0 {
                        println!("  (ignored noise: {raw:?})");
                    }
                    continue;
                }
                let said = match held.take() {
                    Some((before, at)) if at.elapsed() < Duration::from_secs(8) => format!("{} {said}", before.trim_end_matches(['.', ',', '…'])),
                    _ => said,
                };
                if incomplete(&said) {
                    println!("  ... waiting for the rest: {said:?}");
                    log.event(cx.req, "held", json!({"text": said}));
                    held = Some((said, Instant::now()));
                    continue;
                }
                println!("  heard: {said:?}   (end of speech +{} · speech-to-text {})", ms(waited), ms(dt));
                handle(&mut cx, &client, &spec, &said, ended).await;
                println!("\nlistening: just speak, or type a command (q quits)");
            }
        }
    }
    Ok(())
}

/// Run one request (fast path or screenshot agent) and log how it ended.
async fn handle(cx: &mut Ctx<'_>, client: &Client, spec: &Spec, said: &str, t0: Instant) {
    (cx.steps, cx.turns, cx.request) = (Vec::new(), 0, said.to_string());
    cx.apply_check(false).await;
    // "That's wrong" / "good job" is feedback on the previous request, not a command.
    if let Some(r) = feedback(said) {
        if let Some(req) = cx.memory.rescore_last(r, "said") {
            println!("  noted: {req:?} {}", if r > 0.0 { "worked" } else { "did not work" });
            cx.log.event(cx.req, "feedback", json!({"for": req, "reward": r}));
        }
        return;
    }
    // Saying the same thing again right after it "finished" means it didn't work.
    if cx.live && cx.memory.rephrase_of_last(said, unix_ms()) {
        if let Some(req) = cx.memory.rescore_last(-1.0, "rephrased") {
            println!("  learned: the last attempt at {req:?} did not work");
            cx.log.event(cx.req, "feedback", json!({"for": req, "reward": -1.0, "why": "rephrased"}));
        }
    }
    if cx.d.in_corner() {
        println!("  mouse is in a corner (kill switch): move it away first");
        cx.log.event(cx.req, "end", json!({"request": said, "how": "kill_switch_already_on"}));
        return;
    }
    let (route, (how, summary)) = if let Some(cmd) = fast_path(said) {
        println!("  fast path -> {cmd:?}   (+{})", ms(t0.elapsed()));
        let r = cx.act(said, &cmd, false, spec.coords, (1, 1), t0).await;
        if let Err(e) = &r {
            println!("    failed: {e:#}");
        }
        ("fast_path", (if r.is_ok() { "done" } else { "error" }, String::new()))
    } else if let Some(steps) = cx.memory.replay(said) {
        // Worked at least twice the same way: replay it without asking the model.
        println!("  learned (no model) -> {}   (+{})", steps.join(" / "), ms(t0.elapsed()));
        let mut how = "done";
        for step in &steps {
            let Some((cmd, flagged)) = parse_line(step) else { continue };
            match cx.act(step, &cmd, flagged, spec.coords, (1, 1), t0).await {
                Ok(true) => cx.steps.push(step.clone()),
                Ok(false) => {}
                Err(e) => {
                    println!("    failed: {e:#}");
                    how = "error";
                    break;
                }
            }
            // Let each step land; an app or page that is opening needs longer.
            let wait = if matches!(cmd, Cmd::Open(_)) || step.to_lowercase().contains("enter") { 1500 } else { 150 };
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
        ("learned", (how, String::new()))
    } else {
        println!("  screenshot agent: {said:?}");
        let r = agent(cx, client, spec, said, t0).await;
        ("agent", r.unwrap_or_else(|e| {
            println!("  error: {e:#}");
            cx.log.event(cx.req, "error", json!({"error": format!("{e:#}")}));
            ("error", String::new())
        }))
    };
    println!("  total {}", ms(t0.elapsed()));
    let total_ms = t0.elapsed().as_millis() as u64;
    cx.log.event(cx.req, "end", json!({"request": said, "route": route, "how": how, "summary": summary, "total_ms": total_ms, "steps": cx.steps}));
    // Only live runs teach anything (in dry-run nothing happened on screen).
    if cx.live && route != "fast_path" {
        let id = unix_ms();
        // A second look at the screen, in the background: a wrong "done" must not teach the loop.
        if how == "done" {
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
        assert_eq!(parse_line("click 120 45 \"Search\""), Some((Cmd::Click { x: 120.0, y: 45.0, label: "Search".into() }, false)));
        assert_eq!(parse_line("- click 500 20 \"Send\" RISKY"), Some((Cmd::Click { x: 500.0, y: 20.0, label: "Send".into() }, true)));
        assert_eq!(parse_line("type \"cats\""), Some((Cmd::Type("cats".into()), false)));
        assert_eq!(parse_line("press ctrl+l"), Some((Cmd::Press("ctrl+l".into()), false)));
        assert_eq!(parse_line("scroll up 3"), Some((Cmd::Scroll(-3), false)));
        assert_eq!(parse_line("done \"searched\""), Some((Cmd::Done("searched".into()), false)));
        assert_eq!(parse_line("I will now click"), None);
    }

    #[test]
    fn fast_path_rules() {
        assert_eq!(fast_path("Scroll down."), Some(Cmd::Scroll(5)));
        assert_eq!(fast_path("type Hello world."), Some(Cmd::Type("Hello world".into())));
        assert_eq!(fast_path("Press Enter."), Some(Cmd::Press("enter".into())));
        assert_eq!(fast_path("open github dot com"), Some(Cmd::Open("github dot com".into())));
        assert_eq!(fast_path("press the big button"), None);
        assert_eq!(fast_path("Scroll a bit."), Some(Cmd::Scroll(3)));
        assert_eq!(fast_path("Let's go a bit down."), Some(Cmd::Scroll(3)));
        assert_eq!(fast_path("A little bit more."), Some(Cmd::Scroll(3)));
        assert_eq!(fast_path("scroll up 3"), Some(Cmd::Scroll(-3)));
        assert_eq!(fast_path("Go to Google dot com."), Some(Cmd::Open("google dot com".into())));
        assert_eq!(fast_path("go to settings"), None);
        assert_eq!(fast_path("What is the latest DeepSeek model?"), Some(Cmd::Open("https://www.google.com/search?q=what+is+the+latest+deepseek+model".into())));
        assert_eq!(fast_path("what is this button"), None);
        assert!(incomplete("Search for...") && incomplete("For this model, I want you to") && incomplete("Yeah, and..."));
        assert!(!incomplete("Scroll down.") && !incomplete("close that") && !incomplete("But where are you?"));
        assert_eq!(parse_line("scroll down 300"), Some((Cmd::Scroll(15), false)));
        assert_eq!(clauses("Open Chrome and search for cats, then scroll down."), vec!["Open Chrome", "search for cats,", "scroll down"].iter().map(|c| c.trim_end_matches(',').to_string()).collect::<Vec<_>>());
        assert_eq!(clauses("search for salt and pepper recipes"), vec!["search for salt and pepper recipes".to_string()]);
        assert_eq!(clauses("open brave and then go to github"), vec!["open brave".to_string(), "go to github".to_string()]);
        assert_eq!(fast_path("Search for the latest DeepSeek model."), Some(Cmd::Open("https://www.google.com/search?q=the+latest+deepseek+model".into())));
        assert_eq!(fast_path("open the browser and search for c++ news"), Some(Cmd::Open("https://www.google.com/search?q=c%2B%2B+news".into())));
        assert!(matches!(open_target("google-chrome"), Some(Target::App(_))) || open_target("google chrome").is_none());
        assert_eq!(fast_path("click the search box"), None);
    }

    #[test]
    fn risk_check() {
        assert!(is_risky(&Cmd::Click { x: 0.0, y: 0.0, label: "Send".into() }, false));
        assert!(is_risky(&Cmd::Press("shift+delete".into()), false));
        assert!(sends_message("Chat with Sam", &Cmd::Press("enter".into())));
        assert!(!sends_message("go to google.com", &Cmd::Press("enter".into())));
        assert!(is_risky(&Cmd::Scroll(1), true));
        assert!(!is_risky(&Cmd::Click { x: 0.0, y: 0.0, label: "Search".into() }, false));
    }
}

//! `poc run`: say something (or type it), and the computer does it.
//! Push to talk (Enter, speak, Enter) -> local Whisper -> fast-path rules, else the screenshot
//! agent -> risk check -> portal input. Move the mouse into a screen corner to stop.

use std::io::{BufRead, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use ashpd::desktop::screencast::CursorMode;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

use crate::accuracy::parse_point;
use crate::latency::Local;
use crate::llm::{Client, Coords, Spec};
use crate::portal::{named_keysym, Desktop};

const RATE: usize = 16_000;
const MAX_TURNS: usize = 5;
const MAX_COMMANDS: usize = 6; // per turn
const MAX_TIME: Duration = Duration::from_secs(60);
const MAX_EDGE: u32 = 1280;
const RISKY_WORDS: &[&str] = &[
    "send", "delete", "remove", "erase", "move to trash", "pay", "purchase", "buy", "checkout", "place order",
    "submit", "post", "publish", "transfer", "uninstall", "format", "shut down", "shutdown", "reboot", "restart",
    "sudo", "rm ", "password", "sign out", "log out",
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
    Some(dir * words.get(2).and_then(|n| n.parse().ok()).unwrap_or(5))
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

/// Simple requests that need no model: open X, scroll up/down [N], type X, press KEY[+KEY].
fn fast_path(said: &str) -> Option<Cmd> {
    let said = said.trim().trim_end_matches(['.', '!', '?', ',']).trim();
    let said = said.strip_prefix("please ").or(said.strip_prefix("Please ")).unwrap_or(said);
    let lower = said.to_lowercase();
    let words: Vec<&str> = lower.split_whitespace().collect();
    match *words.first()? {
        "open" | "launch" | "start" if words.len() > 1 => {
            let target = rest(said);
            open_target(&target).map(|_| Cmd::Open(target))
        }
        "scroll" => scroll_steps(&words).map(Cmd::Scroll),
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

/// "github dot com" / "youtube.com" -> a URL; otherwise an installed app whose name matches.
fn open_target(what: &str) -> Option<Target> {
    let w = what.trim().to_lowercase().replace(" dot ", ".");
    if w.starts_with("http") || (!w.contains(' ') && w.contains('.')) {
        return Some(Target::Url(if w.starts_with("http") { w } else { format!("https://{w}") }));
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let dirs = [
        format!("{home}/.local/share/applications"),
        format!("{home}/.local/share/flatpak/exports/share/applications"),
        "/var/lib/flatpak/exports/share/applications".into(),
        "/usr/share/applications".into(),
    ];
    let mut partial = None;
    for dir in &dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "desktop") {
                continue;
            }
            let Ok(body) = std::fs::read_to_string(&p) else { continue };
            if body.contains("\nNoDisplay=true") {
                continue;
            }
            let Some(name) = body.lines().find_map(|l| l.strip_prefix("Name=")) else { continue };
            let name = name.to_lowercase();
            let id = p.file_stem()?.to_string_lossy().to_string();
            if name == w {
                return Some(Target::App(id));
            }
            if partial.is_none() && name.split_whitespace().any(|n| n == w) {
                partial = Some(Target::App(id));
            }
        }
    }
    partial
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

/// The microphone stays open (a Bluetooth headset takes ~1.5 s to wake). Push to talk just
/// marks where the request starts and ends in the audio.
struct Mic {
    audio: Arc<Mutex<Vec<i16>>>,
    child: Child,
}

impl Mic {
    fn start() -> Result<Self> {
        let mut child = Command::new("pw-record")
            .args(["--raw", "--rate", "16000", "--channels", "1", "--format", "s16", "-"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("pw-record (PipeWire) is needed for the microphone")?;
        let mut out = child.stdout.take().unwrap();
        let audio = Arc::new(Mutex::new(Vec::new()));
        let a = audio.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 3200];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                // ponytail: a dropped odd byte would misalign samples; pw-record writes whole samples.
                let mut a = a.lock().unwrap();
                a.extend(buf[..n].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
                if a.len() > RATE * 120 {
                    a.drain(..RATE * 60); // ponytail: requests longer than 1 minute lose their start
                }
            }
        });
        Ok(Self { audio, child })
    }

    /// Push to talk pressed: drop older audio but keep the last 300 ms, so the first word is never clipped.
    fn begin(&self) {
        let mut a = self.audio.lock().unwrap();
        let len = a.len();
        a.drain(..len.saturating_sub(RATE * 3 / 10));
    }

    /// Push to talk released: everything since `begin`.
    fn take(&self) -> Vec<f32> {
        self.audio.lock().unwrap().iter().map(|s| *s as f32 / 32768.0).collect()
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        let _ = self.child.kill();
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
    let _ = std::fs::create_dir_all("out").and_then(|_| std::fs::write("out/last-screenshot.jpg", &jpeg));
    Ok((jpeg, sw, sh))
}

fn system_prompt(coords: Coords, w: u32, h: u32) -> String {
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
scroll down N | scroll up N\n\
open \"App name or website\"\n\
done \"short summary\"   (only when the screenshot shows the request is complete)\n\
Write only the steps you can take on this screen. After a click that opens or changes something, stop: \
you will get a new screenshot. End a line with RISKY if it sends, deletes, buys, posts or cannot be undone. \
Never type passwords."
    )
}

struct Ctx<'a> {
    d: &'a Desktop,
    live: bool,
    input: &'a mut UnboundedReceiver<String>,
}

impl Ctx<'_> {
    /// Risk check, then run one command. `size` is the screenshot the coordinates refer to.
    async fn act(&mut self, cmd: &Cmd, flagged: bool, coords: Coords, size: (u32, u32)) -> Result<bool> {
        if is_risky(cmd, flagged) {
            println!("  ! risky: {cmd:?}{}", if flagged { " (flagged by the model)" } else { "" });
            if !self.live {
                println!("    dry-run: would ask before doing it");
                return Ok(true);
            }
            println!("    Do it? type y + Enter, anything else skips");
            let ok = self.input.recv().await.is_some_and(|a| a.trim().eq_ignore_ascii_case("y"));
            if !ok {
                println!("    skipped");
                return Ok(false);
            }
        }
        if !self.live {
            println!("    dry-run: {cmd:?}");
            return Ok(true);
        }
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
        Ok(true)
    }
}

fn ms(d: Duration) -> String {
    format!("{} ms", d.as_millis())
}

async fn agent(cx: &mut Ctx<'_>, client: &Client, spec: &Spec, said: &str, t0: Instant) -> Result<()> {
    let mut history: Vec<String> = Vec::new();
    let turns = if cx.live { MAX_TURNS } else { 1 };
    for turn in 1..=turns {
        if t0.elapsed() > MAX_TIME {
            println!("  stopped: 60 s limit");
            return Ok(());
        }
        let (jpeg, w, h) = screenshot(cx.d)?;
        let done_so_far = if history.is_empty() { String::new() } else { format!("\nAlready done:\n{}", history.join("\n")) };
        let user = format!("Request: {said}{done_so_far}");
        let (tx, mut rx) = unbounded_channel();
        let t_turn = Instant::now();
        let system = system_prompt(spec.coords, w, h);
        let stream = client.chat_stream(spec, &system, &user, Some(&jpeg), Some(tx));
        let exec = async {
            let (mut n, mut finished, mut stopped) = (0, false, false);
            while let Some(line) = rx.recv().await {
                if line.trim().is_empty() {
                    continue;
                }
                let Some((cmd, flagged)) = parse_line(&line) else {
                    println!("  ? not a command: {}", line.trim());
                    continue;
                };
                if let Cmd::Done(summary) = &cmd {
                    println!("  done: {summary}   (+{} since you finished)", ms(t0.elapsed()));
                    finished = true;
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
                println!("  turn {turn} -> {}   (+{})", line.trim(), ms(t0.elapsed()));
                match cx.act(&cmd, flagged, spec.coords, (w, h)).await {
                    Ok(true) => history.push(line.trim().to_string()),
                    Ok(false) => {}
                    Err(e) => println!("    failed: {e:#}"),
                }
                n += 1;
            }
            (n, finished, stopped)
        };
        let (streamed, (n, finished, stopped)) = tokio::join!(stream, exec);
        let s = streamed?;
        println!("  turn {turn}: planner first line {} · reply {}", ms(s.first_line), ms(t_turn.elapsed()));
        if stopped {
            println!("  STOPPED: mouse in a screen corner");
            return Ok(());
        }
        if finished || n == 0 || !cx.live {
            return Ok(());
        }
        // Let the screen react before the next screenshot; the corner still stops us.
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if cx.d.in_corner() {
                println!("  STOPPED: mouse in a screen corner");
                return Ok(());
            }
        }
    }
    println!("  stopped: {turns} turns without done");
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
    anyhow::ensure!(Path::new(&format!("models/ggml-{whisper}.bin")).exists(), "missing poc/models/ggml-{whisper}.bin");
    let (stt, t) = Local::load(&whisper)?;
    println!("speech-to-text: local whisper {whisper}, loaded in {}", ms(t));
    let mic = Mic::start()?;
    let d = Desktop::open(CursorMode::METADATA).await.context("portal session (approve the GNOME dialog the first time)")?;
    d.wait_frame(Duration::from_secs(5)).await?;
    let client = Client::new()?;
    let t = Instant::now();
    if let Err(e) = client.chat(&spec, "Reply with OK.", "ping", None).await {
        println!("planner warm-up failed: {e:#}");
    }
    println!("planner: {} ({:?} coordinates), connection warmed in {}", spec.label(), spec.coords, ms(t.elapsed()));
    tokio::time::sleep(Duration::from_millis(300)).await;
    match *d.cursor.lock().unwrap() {
        Some((x, y)) => println!("kill switch armed: pointer seen at {x},{y}"),
        None => println!("kill switch: pointer not seen yet (it shows up once the mouse moves)"),
    }
    println!(
        "{}. Kill switch: move the mouse into any screen corner.",
        if live { "LIVE: commands really run" } else { "DRY-RUN: nothing is clicked (add --live to act)" }
    );

    let (tx, mut input) = unbounded_channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let mut cx = Ctx { d: &d, live, input: &mut input };
    loop {
        println!("\n[Enter] to talk, or type a command (q quits)");
        let Some(line) = cx.input.recv().await else { break };
        let (said, t0) = if line.trim().is_empty() {
            mic.begin();
            println!("  listening... Enter to stop");
            if cx.input.recv().await.is_none() {
                break;
            }
            let t0 = Instant::now();
            let audio = mic.take();
            let (heard, dt) = stt.transcribe(&audio)?;
            println!("  heard: {heard:?}   (speech-to-text {} for {:.1} s of audio)", ms(dt), audio.len() as f64 / RATE as f64);
            (heard, t0)
        } else if matches!(line.trim(), "q" | "quit" | "exit") {
            break;
        } else {
            (line.trim().to_string(), Instant::now())
        };
        if said.is_empty() {
            continue;
        }
        if d.in_corner() {
            println!("  mouse is in a corner (kill switch): move it away first");
            continue;
        }
        if let Some(cmd) = fast_path(&said) {
            println!("  fast path -> {cmd:?}   (+{})", ms(t0.elapsed()));
            if let Err(e) = cx.act(&cmd, false, spec.coords, (1, 1)).await {
                println!("    failed: {e:#}");
            }
            println!("  total {}", ms(t0.elapsed()));
            continue;
        }
        println!("  screenshot agent");
        if let Err(e) = agent(&mut cx, &client, &spec, &said, t0).await {
            println!("  error: {e:#}");
        }
        println!("  total {}", ms(t0.elapsed()));
    }
    Ok(())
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
        assert_eq!(fast_path("click the search box"), None);
    }

    #[test]
    fn risk_check() {
        assert!(is_risky(&Cmd::Click { x: 0.0, y: 0.0, label: "Send".into() }, false));
        assert!(is_risky(&Cmd::Press("shift+delete".into()), false));
        assert!(is_risky(&Cmd::Scroll(1), true));
        assert!(!is_risky(&Cmd::Click { x: 0.0, y: 0.0, label: "Search".into() }, false));
    }
}

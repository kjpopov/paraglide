//! Listening and speaking. The mic is always on (or push-to-talk): Silero VAD finds the end of
//! each request, local Whisper transcribes it. Replies can be spoken aloud.

pub mod stt;

use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use silero_vad_crs::SileroVad;
use tokio::sync::mpsc::UnboundedSender;

pub(crate) const RATE: usize = 16_000;
pub(crate) const CHUNK: usize = 512; // Silero's 32 ms window
pub(crate) const END_SILENCE_MS: u32 = 300; // question 3: no request was cut off at 300 ms
pub(crate) const MIN_SPEECH_MS: u32 = 250; // shorter blips (coughs, clicks) are not requests
pub(crate) const MAX_SPEECH: usize = RATE * 15;
/// Quiet this long and the request is probably over: transcribe and understand it now, while the
/// VAD waits out the rest of END_SILENCE_MS. If no more speech comes, that transcript is final.
pub(crate) const SETTLE_MS: u32 = 64;
pub(crate) const PARTIAL_EVERY: usize = 16; // chunks (~0.5 s): transcribe what has been said so far

pub(crate) enum Event {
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
pub(crate) struct Listener(Option<Child>, Arc<AtomicBool>);

impl Listener {
    /// Has the mic delivered any real sound yet? (A missing or muted mic sends silence or exact zeros.)
    pub(crate) fn hears_signal(&self) -> bool {
        self.1.load(Ordering::Relaxed)
    }

    pub(crate) fn start(tx: UnboundedSender<Event>) -> Result<Self> {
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
            None => (None, Box::new(crate::platform::windows::mic()?)),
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
                        || (crate::app::settings::PTT.load(Ordering::Relaxed) && !crate::app::settings::HELD.load(Ordering::Relaxed));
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

pub(crate) fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// True while Paraglide speaks a reply: the mic hears silence then, so its own voice is not a request.
pub(crate) static SPEAKING: AtomicBool = AtomicBool::new(false);

/// Speak a reply aloud, on this computer, when PARAGLIDE_SPEAK=1. Linux: spd-say or espeak-ng;
/// Windows: the built-in speech synthesizer.
pub(crate) fn speak(text: &str) {
    if !crate::app::settings::speak() || text.trim().is_empty() {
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

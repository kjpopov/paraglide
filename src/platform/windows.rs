//! Windows: screen frames from xcap, pointer and keys through SendInput (enigo).
//! Preview: built by CI, not yet tried on a real Windows desktop.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};

use crate::platform::{Click, Cursor, Frame, Latest};

pub struct Desktop {
    input: Mutex<Enigo>,
    /// Screen size in the coordinates the pointer uses (scaled by Windows display scaling).
    pub logical: (i32, i32),
    pub latest: Latest,
    pub frames: Arc<Mutex<u64>>,
    pub cursor: Cursor,
    moved_to: Mutex<(i32, i32)>,
    moved_at: Mutex<Instant>,
    /// Set when Esc is pressed twice within a second (watched in the background).
    esc_twice: Arc<std::sync::atomic::AtomicBool>,
}

/// Watch for Esc pressed twice within a second, anywhere.
fn watch_esc() -> Arc<std::sync::atomic::AtomicBool> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE};
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let f = flag.clone();
    std::thread::spawn(move || {
        let (mut down, mut last) = (false, None::<Instant>);
        loop {
            std::thread::sleep(Duration::from_millis(25));
            let now_down = unsafe { GetAsyncKeyState(VK_ESCAPE as i32) } as u16 & 0x8000 != 0;
            if now_down && !down {
                if last.is_some_and(|t| t.elapsed() < Duration::from_secs(1)) {
                    f.store(true, std::sync::atomic::Ordering::Relaxed);
                    last = None;
                } else {
                    last = Some(Instant::now());
                }
            }
            down = now_down;
        }
    });
    flag
}

fn primary() -> Result<xcap::Monitor> {
    let all = xcap::Monitor::all()?;
    let i = all.iter().position(|m| m.is_primary().unwrap_or(false)).unwrap_or(0);
    all.into_iter().nth(i).context("no monitor")
}

impl Desktop {
    /// Push-to-talk: `held` follows the Right Ctrl key.
    pub fn watch_talk_key(held: &'static std::sync::atomic::AtomicBool) {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_RCONTROL};
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(20));
            let down = unsafe { GetAsyncKeyState(VK_RCONTROL as i32) } as u16 & 0x8000 != 0;
            held.store(down, std::sync::atomic::Ordering::Relaxed);
        });
    }

    pub async fn start() -> Result<Self> {
        let input = Enigo::new(&Settings::default()).map_err(|e| anyhow!("input: {e}"))?;
        let logical = input.main_display()?;
        let cursor: Cursor = Arc::new(Mutex::new(input.location().ok()));
        primary()?.capture_image().context("screen capture")?;
        let latest: Latest = Arc::new(Mutex::new(None));
        let frames = Arc::new(Mutex::new(0u64));
        let (l, f) = (latest.clone(), frames.clone());
        // ponytail: polls the screen ~8 times a second; Windows.Graphics.Capture would push only changes.
        std::thread::spawn(move || {
            let Ok(mon) = primary() else { return };
            let mut last = 0u64;
            loop {
                if let Ok(img) = mon.capture_image() {
                    let (width, height) = (img.width(), img.height());
                    let raw = img.into_raw();
                    // A cheap fingerprint: the frame counter moves only when the screen changed, as on Linux.
                    let sig = raw.iter().step_by(4 * 61).fold(0u64, |a, &b| a.wrapping_mul(31).wrapping_add(b as u64));
                    if sig != last {
                        last = sig;
                        *f.lock().unwrap() += 1;
                    }
                    *l.lock().unwrap() = Some(Frame { width, height, stride: width as usize * 4, bgr: false, raw, at: Instant::now() });
                }
                std::thread::sleep(Duration::from_millis(120));
            }
        });
        Ok(Self { input: Mutex::new(input), logical, latest, frames, cursor, moved_to: Mutex::new((-1, -1)), moved_at: Mutex::new(Instant::now()), esc_twice: watch_esc() })
    }

    /// Kill switch: did the user put the pointer in a screen corner (and not us)?
    pub fn in_corner(&self) -> bool {
        let Ok((x, y)) = self.input.lock().unwrap().location() else { return false };
        *self.cursor.lock().unwrap() = Some((x, y));
        let (w, h) = self.logical;
        let near = |v: i32, max: i32| v <= 5 || v >= max - 6;
        let (mx, my) = *self.moved_to.lock().unwrap();
        near(x, w) && near(y, h) && ((mx - x).abs() > 3 || (my - y).abs() > 3)
    }

    /// A request starts: the pointer's position now counts as ours.
    pub fn arm(&self) {
        if let Ok(p) = self.input.lock().unwrap().location() {
            *self.moved_to.lock().unwrap() = p;
        }
        self.esc_twice.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Esc twice, or the mouse moved since we last moved it.
    pub fn user_took_over(&self) -> bool {
        if self.esc_twice.swap(false, std::sync::atomic::Ordering::Relaxed) {
            return true;
        }
        if self.moved_at.lock().unwrap().elapsed() < Duration::from_millis(250) {
            return false;
        }
        let Ok((x, y)) = self.input.lock().unwrap().location() else { return false };
        let (mx, my) = *self.moved_to.lock().unwrap();
        mx >= 0 && ((mx - x).abs() > 40 || (my - y).abs() > 40)
    }

    /// A key combination given as X keysyms (`ctrl+l`): press in order, release in reverse.
    pub async fn press(&self, keysyms: &[i32]) -> Result<()> {
        let keys: Vec<Key> = keysyms.iter().map(|&k| key(k).with_context(|| format!("key {k:#x} isn't supported on Windows yet"))).collect::<Result<_>>()?;
        let mut e = self.input.lock().unwrap();
        for k in &keys {
            e.key(*k, Direction::Press)?;
        }
        for k in keys.iter().rev() {
            e.key(*k, Direction::Release)?;
        }
        Ok(())
    }

    pub async fn type_text(&self, text: &str) -> Result<()> {
        Ok(self.input.lock().unwrap().text(text)?)
    }

    /// Scroll by mouse-wheel steps; positive is down.
    pub async fn scroll(&self, steps: i32) -> Result<()> {
        Ok(self.input.lock().unwrap().scroll(steps, Axis::Vertical)?)
    }

    pub async fn click(&self, x: f64, y: f64, how: Click) -> Result<()> {
        let (x, y) = (x.round() as i32, y.round() as i32);
        *self.moved_to.lock().unwrap() = (x, y);
        *self.moved_at.lock().unwrap() = Instant::now();
        let mut e = self.input.lock().unwrap();
        e.move_mouse(x, y, Coordinate::Abs)?;
        match how {
            Click::Left => e.button(Button::Left, Direction::Click)?,
            Click::Double => {
                e.button(Button::Left, Direction::Click)?;
                e.button(Button::Left, Direction::Click)?;
            }
            Click::Right => e.button(Button::Right, Direction::Click)?,
        }
        Ok(())
    }

    /// Press at one point, move in small steps (apps need to see motion), release at the other.
    pub async fn drag(&self, from: (f64, f64), to: (f64, f64)) -> Result<()> {
        let at = |t: f64| ((from.0 + (to.0 - from.0) * t).round() as i32, (from.1 + (to.1 - from.1) * t).round() as i32);
        {
            let mut e = self.input.lock().unwrap();
            e.move_mouse(at(0.0).0, at(0.0).1, Coordinate::Abs)?;
            e.button(Button::Left, Direction::Press)?;
        }
        for i in 1..=12 {
            let (x, y) = at(i as f64 / 12.0);
            *self.moved_to.lock().unwrap() = (x, y);
            *self.moved_at.lock().unwrap() = Instant::now();
            self.input.lock().unwrap().move_mouse(x, y, Coordinate::Abs)?;
            tokio::time::sleep(Duration::from_millis(12)).await;
        }
        Ok(self.input.lock().unwrap().button(Button::Left, Direction::Release)?)
    }

    pub async fn wait_frame(&self, timeout: Duration) -> Result<()> {
        let t = Instant::now();
        while self.latest.lock().unwrap().is_none() {
            if t.elapsed() > timeout {
                bail!("no frame within {timeout:?}");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(())
    }
}

/// X keysym (see `desktop::named_keysym`) to the Windows key.
fn key(k: i32) -> Option<Key> {
    const F: [Key; 12] = [Key::F1, Key::F2, Key::F3, Key::F4, Key::F5, Key::F6, Key::F7, Key::F8, Key::F9, Key::F10, Key::F11, Key::F12];
    Some(match k {
        0xff0d => Key::Return,
        0xff09 => Key::Tab,
        0xff1b => Key::Escape,
        0xff08 => Key::Backspace,
        0xffff => Key::Delete,
        0x20 => Key::Space,
        0xff50 => Key::Home,
        0xff57 => Key::End,
        0xff55 => Key::PageUp,
        0xff56 => Key::PageDown,
        0xff51 => Key::LeftArrow,
        0xff52 => Key::UpArrow,
        0xff53 => Key::RightArrow,
        0xff54 => Key::DownArrow,
        0xffe1 | 0xffe2 => Key::Shift,
        0xffe3 | 0xffe4 => Key::Control,
        0xffe9 | 0xffea => Key::Alt,
        0xffeb | 0xffec => Key::Meta,
        0x1008ff13 => Key::VolumeUp,
        0x1008ff11 => Key::VolumeDown,
        0x1008ff12 => Key::VolumeMute,
        0x1008ff14 => Key::MediaPlayPause,
        0x1008ff17 => Key::MediaNextTrack,
        0x1008ff16 => Key::MediaPrevTrack,
        0xffbe..=0xffc9 => F[(k - 0xffbe) as usize],
        0x21..=0x7e => Key::Unicode((k as u8 as char).to_ascii_lowercase()),
        _ => return None,
    })
}

/// The default microphone as 16 kHz mono s16le bytes (what `pw-record` gives on Linux).
pub fn mic() -> Result<std::io::PipeReader> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::io::Write;
    let (reader, mut writer) = std::io::pipe()?;
    let (ok_tx, ok_rx) = std::sync::mpsc::channel();
    // A cpal stream must stay on the thread that made it: this thread keeps it alive.
    std::thread::spawn(move || {
        let open = || -> Result<cpal::Stream> {
            let dev = cpal::default_host().default_input_device().context("no microphone")?;
            let cfg = dev.default_input_config()?;
            anyhow::ensure!(cfg.sample_format() == cpal::SampleFormat::F32, "microphone format {:?} isn't supported yet", cfg.sample_format());
            let (ch, step) = (cfg.channels() as usize, cfg.sample_rate() as f64 / crate::voice::stt::RATE as f64);
            let mut pos = 0.0f64;
            // ponytail: keep every step-th sample, no low-pass; fine for speech at 48 kHz, a resampler if not.
            let stream = dev.build_input_stream(
                cfg.config(),
                move |data: &[f32], _: &cpal::InputCallbackInfo| {
                    let mut out = Vec::with_capacity(data.len() / ch / 2);
                    for frame in data.chunks(ch) {
                        pos += 1.0;
                        if pos >= step {
                            pos -= step;
                            let s = frame.iter().sum::<f32>() / ch as f32;
                            out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes());
                        }
                    }
                    let _ = writer.write_all(&out);
                },
                |e| eprintln!("microphone: {e}"),
                None,
            )?;
            stream.play()?;
            Ok(stream)
        };
        match open() {
            Ok(_stream) => {
                let _ = ok_tx.send(Ok(()));
                loop {
                    std::thread::park();
                }
            }
            Err(e) => {
                let _ = ok_tx.send(Err(e));
            }
        }
    });
    ok_rx.recv()??;
    Ok(reader)
}

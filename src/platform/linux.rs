//! Question 1: can Rust see and click on GNOME Wayland?
//! One RemoteDesktop + ScreenCast portal session: PipeWire frames in, pointer and keys out.

use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};

use crate::platform::{char_keysym, state_dir, Click, Cursor, Frame, Latest};
use ashpd::desktop::remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use pipewire as pw;
use pw::spa;

const BTN_LEFT: i32 = 0x110; // evdev
const BTN_RIGHT: i32 = 0x111;

pub struct Desktop {
    rd: RemoteDesktop,
    session: Session<RemoteDesktop>,
    pub node: u32,
    /// Stream size in logical pixels, the space pointer coordinates use.
    pub logical: (i32, i32),
    pub latest: Latest,
    pub frames: Arc<Mutex<u64>>,
    pub cursor: Cursor,
    /// Where we last put the pointer, so our own moves don't trip the corner kill switch.
    pub moved_to: Mutex<(f64, f64)>,
    /// When we last moved it: GNOME reports our own moves late.
    moved_at: Mutex<Instant>,
}

fn token_path() -> std::path::PathBuf {
    state_dir().join("portal-restore-token")
}

impl Desktop {
    /// Push-to-talk: bind a "Hold to talk" shortcut through the desktop's GlobalShortcuts portal
    /// (Ctrl+Space unless you change it in the desktop's keyboard settings); `held` follows it.
    /// If the desktop can't, the mic stays open, as without push-to-talk.
    pub fn watch_talk_key(held: &'static std::sync::atomic::AtomicBool) {
        use std::sync::atomic::Ordering::Relaxed;
        std::thread::spawn(move || {
            let run = async {
                use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
                use futures_util::StreamExt;
                let gs = GlobalShortcuts::new().await?;
                let session = gs.create_session(Default::default()).await?;
                let talk = NewShortcut::new("talk", "Hold to talk to Paraglide").preferred_trigger("CTRL+space");
                gs.bind_shortcuts(&session, &[talk], None, Default::default()).await?.response()?;
                let (mut down, mut up) = (gs.receive_activated().await?, gs.receive_deactivated().await?);
                loop {
                    tokio::select! {
                        Some(_) = down.next() => held.store(true, Relaxed),
                        Some(_) = up.next() => held.store(false, Relaxed),
                        else => break,
                    }
                }
                drop(session);
                anyhow::Ok(())
            };
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
            if let Err(e) = rt.block_on(run) {
                held.store(true, Relaxed);
                eprintln!("push-to-talk unavailable ({e:#}); the mic stays open");
                crate::app::bridge::ui_send(serde_json::json!({"event": "settings_error", "error": format!("Push-to-talk isn't available on this desktop ({e:#}); the mic stays open.")}));
            }
        });
    }

    /// The session the agent uses: pointer position from cursor metadata (for the kill switch).
    pub async fn start() -> Result<Self> {
        Self::open(CursorMode::METADATA).await.context("portal session (approve the GNOME dialog the first time)")
    }

    pub async fn open(cursor_mode: CursorMode) -> Result<Self> {
        let token = std::fs::read_to_string(token_path()).ok();
        let rd = RemoteDesktop::new().await?;
        let sc = Screencast::new().await?;
        let session = rd.create_session(Default::default()).await?;
        // In a combined session the persist mode and token belong to SelectDevices.
        rd.select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(token.as_deref()),
        )
        .await?;
        sc.select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_cursor_mode(cursor_mode)
                .set_sources(SourceType::MONITOR)
                .set_multiple(false),
        )
        .await?;
        let started = rd.start(&session, None, Default::default()).await?.response()?;
        if let Some(t) = started.restore_token() {
            let p = token_path();
            std::fs::create_dir_all(p.parent().unwrap())?;
            std::fs::write(&p, t)?;
        }
        let stream = started.streams().first().ok_or_else(|| anyhow!("portal returned no stream"))?;
        let node = stream.pipe_wire_node_id();
        let logical = stream.size().unwrap_or((0, 0));
        let fd = sc.open_pipe_wire_remote(&session, Default::default()).await?;

        let latest: Latest = Arc::new(Mutex::new(None));
        let frames = Arc::new(Mutex::new(0u64));
        let cursor: Cursor = Arc::new(Mutex::new(None));
        let (l, f, c) = (latest.clone(), frames.clone(), cursor.clone());
        std::thread::spawn(move || {
            if let Err(e) = run_stream(fd, node, l, f, c) {
                eprintln!("pipewire: {e:#}");
            }
        });
        Ok(Self { rd, session, node, logical, latest, frames, cursor, moved_to: Mutex::new((-1.0, -1.0)), moved_at: Mutex::new(Instant::now()) })
    }

    pub async fn move_to(&self, x: f64, y: f64) -> Result<()> {
        *self.moved_to.lock().unwrap() = (x, y);
        *self.moved_at.lock().unwrap() = Instant::now();
        Ok(self.rd.notify_pointer_motion_absolute(&self.session, self.node, x, y, Default::default()).await?)
    }

    /// Kill switch: did the user put the pointer in a screen corner (and not us)?
    /// ponytail: assumes scale 1 (stream pixels == logical pixels), as measured in question 1.
    pub fn in_corner(&self) -> bool {
        let Some((x, y)) = *self.cursor.lock().unwrap() else { return false };
        let (w, h) = self.logical;
        let near = |v: i32, max: i32| v <= 5 || v >= max - 6;
        let (mx, my) = *self.moved_to.lock().unwrap();
        // GNOME reports positions a few pixels off ours (and late), so "ours" is generous.
        let ours = (mx - x as f64).abs() < 20.0 && (my - y as f64).abs() < 20.0;
        near(x, w) && near(y, h) && !ours
    }

    /// A request starts: the pointer's position now counts as ours.
    pub fn arm(&self) {
        if let Some((x, y)) = *self.cursor.lock().unwrap() {
            *self.moved_to.lock().unwrap() = (x as f64, y as f64);
        }
    }

    /// Did the user move the mouse since we last did? (Wayland lets no app read the keyboard, so
    /// on Linux the mouse is how you take over.)
    pub fn user_took_over(&self) -> bool {
        if self.moved_at.lock().unwrap().elapsed() < Duration::from_millis(400) {
            return false;
        }
        let Some((x, y)) = *self.cursor.lock().unwrap() else { return false };
        let (mx, my) = *self.moved_to.lock().unwrap();
        mx >= 0.0 && ((mx - x as f64).abs() > 40.0 || (my - y as f64).abs() > 40.0)
    }

    /// Press and release one X keysym.
    pub async fn key(&self, keysym: i32, state: KeyState) -> Result<()> {
        Ok(self.rd.notify_keyboard_keysym(&self.session, keysym, state, Default::default()).await?)
    }

    /// A key combination such as `ctrl+l` or `Return`: press in order, release in reverse.
    pub async fn press(&self, keysyms: &[i32]) -> Result<()> {
        for k in keysyms {
            self.key(*k, KeyState::Pressed).await?;
        }
        for k in keysyms.iter().rev() {
            self.key(*k, KeyState::Released).await?;
        }
        Ok(())
    }

    /// Type text one character at a time (the compositor picks keycodes and Shift).
    pub async fn type_text(&self, text: &str) -> Result<()> {
        for c in text.chars() {
            self.press(&[char_keysym(c)]).await?;
        }
        Ok(())
    }

    /// Scroll by mouse-wheel steps; positive is down.
    pub async fn scroll(&self, steps: i32) -> Result<()> {
        Ok(self.rd.notify_pointer_axis_discrete(&self.session, Axis::Vertical, steps, Default::default()).await?)
    }

    pub async fn click(&self, x: f64, y: f64, how: Click) -> Result<()> {
        self.move_to(x, y).await?;
        let (button, times) = match how {
            Click::Left => (BTN_LEFT, 1),
            Click::Double => (BTN_LEFT, 2),
            Click::Right => (BTN_RIGHT, 1),
        };
        for _ in 0..times {
            self.button(button, KeyState::Pressed).await?;
            self.button(button, KeyState::Released).await?;
        }
        Ok(())
    }

    async fn button(&self, button: i32, state: KeyState) -> Result<()> {
        Ok(self.rd.notify_pointer_button(&self.session, button, state, Default::default()).await?)
    }

    /// Press at one point, move in small steps (apps need to see motion), release at the other.
    pub async fn drag(&self, from: (f64, f64), to: (f64, f64)) -> Result<()> {
        self.move_to(from.0, from.1).await?;
        self.button(BTN_LEFT, KeyState::Pressed).await?;
        for i in 1..=12 {
            let t = i as f64 / 12.0;
            self.move_to(from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t).await?;
            tokio::time::sleep(Duration::from_millis(12)).await;
        }
        self.button(BTN_LEFT, KeyState::Released).await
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

fn run_stream(fd: OwnedFd, node: u32, latest: Latest, frames: Arc<Mutex<u64>>, cursor: Cursor) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd_rc(fd, None)?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "paraglide",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let _listener = stream
        .add_local_listener_with_user_data(spa::param::video::VideoInfoRaw::default())
        .param_changed(|stream, info, id, param| {
            if let Some(param) = param {
                if id == spa::param::ParamType::Format.as_raw() {
                    let _ = info.parse(param);
                    // Ask for cursor metadata (used only when the session's cursor mode is METADATA).
                    if let Ok(bytes) = cursor_meta_param() {
                        if let Some(pod) = spa::pod::Pod::from_bytes(&bytes) {
                            let _ = stream.update_params(&mut [pod]);
                        }
                    }
                }
            }
        })
        .process(move |stream, info| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let at = Instant::now();
            if let Some(c) = buffer.find_meta::<spa::buffer::meta::MetaCursor>() {
                if c.id() != 0 {
                    *cursor.lock().unwrap() = Some((c.position().x, c.position().y));
                }
            }
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let (w, h) = (info.size().width, info.size().height);
            let stride = d.chunk().stride().max(0) as usize;
            let size = d.chunk().size() as usize;
            let Some(bytes) = d.data() else { return }; // dmabuf without mapping: skip
            if w == 0 || size == 0 || stride < w as usize * 4 {
                return;
            }
            if size < stride * h as usize {
                return;
            }
            let bgr = matches!(info.format(), spa::param::video::VideoFormat::BGRx | spa::param::video::VideoFormat::BGRA);
            let raw = bytes[..size].to_vec(); // one memcpy; conversion happens only when a frame is used
            *latest.lock().unwrap() = Some(Frame { width: w, height: h, stride, bgr, raw, at });
            *frames.lock().unwrap() += 1;
        })
        .register()?;

    use spa::param::format::{FormatProperties as P, MediaSubtype, MediaType};
    use spa::param::video::VideoFormat as F;
    let obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(P::MediaType, Id, MediaType::Video),
        spa::pod::property!(P::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(P::VideoFormat, Choice, Enum, Id, F::BGRx, F::BGRx, F::BGRA, F::RGBx, F::RGBA),
        spa::pod::property!(
            P::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle { width: 1920, height: 1080 },
            spa::utils::Rectangle { width: 1, height: 1 },
            spa::utils::Rectangle { width: 8192, height: 8192 }
        ),
        spa::pod::property!(
            P::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 30, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 144, denom: 1 }
        ),
    );
    let bytes = spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .map_err(|e| anyhow!("pod: {e:?}"))?
        .0
        .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&bytes).context("pod bytes")?];
    // No modifiers offered, so the compositor sends shared memory, which MAP_BUFFERS maps for us.
    stream.connect(
        spa::utils::Direction::Input,
        Some(node),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    mainloop.run();
    Ok(())
}

/// A ParamMeta pod asking for SPA_META_Cursor with room for a 64x64 cursor bitmap.
fn cursor_meta_param() -> Result<Vec<u8>> {
    use spa::sys;
    let size = |side: usize| (std::mem::size_of::<sys::spa_meta_cursor>() + std::mem::size_of::<sys::spa_meta_bitmap>() + side * side * 4) as i32;
    let obj = spa::pod::Object {
        type_: spa::utils::SpaTypes::ObjectParamMeta.as_raw(),
        id: spa::param::ParamType::Meta.as_raw(),
        properties: vec![
            spa::pod::Property::new(sys::SPA_PARAM_META_type, spa::pod::Value::Id(spa::utils::Id(sys::SPA_META_Cursor))),
            spa::pod::Property::new(sys::SPA_PARAM_META_size, spa::pod::Value::Choice(spa::pod::ChoiceValue::Int(spa::utils::Choice(
                    spa::utils::ChoiceFlags::empty(),
                    spa::utils::ChoiceEnum::Range { default: size(64), min: size(1), max: size(1024) },
                )))),
        ],
    };
    Ok(spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &spa::pod::Value::Object(obj))
        .map_err(|e| anyhow!("pod: {e:?}"))?
        .0
        .into_inner())
}

/// `portal [--move] [--click X Y]`: open the session, report frame timing, save one frame,
/// optionally move the pointer (harmless) or click at logical X Y.
pub async fn selftest(args: &[String]) -> Result<()> {
    if args.first().is_some_and(|a| a == "--cursor") {
        // Kill-switch check: does cursor metadata report where the pointer is?
        let d = Desktop::open(CursorMode::METADATA).await?;
        d.wait_frame(Duration::from_secs(5)).await?;
        for (x, y) in [(300.0, 200.0), (900.0, 500.0), (5.0, 5.0)] {
            d.move_to(x, y).await?;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let seen = *d.cursor.lock().unwrap();
            println!("moved to {x},{y} -> metadata says {seen:?}; in_corner (our own move, so false) = {}", d.in_corner());
        }
        d.move_to(900.0, 500.0).await?;
        return Ok(());
    }
    let t0 = Instant::now();
    let d = Desktop::open(CursorMode::EMBEDDED).await.context("portal session (approve the GNOME dialog the first time)")?;
    println!("session started in {:?}; stream node {} logical size {:?}", t0.elapsed(), d.node, d.logical);

    let t1 = Instant::now();
    d.wait_frame(Duration::from_secs(5)).await?;
    println!("first frame after {:?}", t1.elapsed());

    // Frames arrive on screen damage only; nudge the pointer so there is something to send.
    let (w, h) = (d.logical.0 as f64, d.logical.1 as f64);
    let n0 = *d.frames.lock().unwrap();
    let t2 = Instant::now();
    let mut move_lat = Vec::new();
    for i in 0..60 {
        let a = i as f64 / 60.0 * std::f64::consts::TAU;
        let t = Instant::now();
        d.move_to(w / 2.0 + 40.0 * a.cos(), h / 2.0 + 40.0 * a.sin()).await?;
        move_lat.push(t.elapsed());
        tokio::time::sleep(Duration::from_millis(16)).await;
    }
    let secs = t2.elapsed().as_secs_f64();
    let n = *d.frames.lock().unwrap() - n0;
    move_lat.sort();
    println!(
        "while moving: {:.1} frames/s; pointer call p50 {:?} p95 {:?}",
        n as f64 / secs,
        move_lat[move_lat.len() / 2],
        move_lat[move_lat.len() * 95 / 100]
    );

    // Input-to-pixels: settle, take a reference frame, move far, and time until the
    // pixels around the target change (the embedded cursor drawn there).
    let scale = |d: &Desktop| d.latest.lock().unwrap().as_ref().map_or(1.0, |f| f.width as f64 / w.max(1.0));
    let mut hits = Vec::new();
    for (k, (tx, ty)) in [(w / 4.0, h / 4.0), (w * 0.75, h / 4.0), (w * 0.75, h * 0.75), (w / 4.0, h * 0.75), (w / 2.0, h / 2.0)].into_iter().enumerate() {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let reference = d.latest.lock().unwrap().take();
        let Some(reference) = reference else { bail!("no reference frame") };
        let s = scale(&d).max(reference.width as f64 / w.max(1.0));
        let (px, py) = ((tx * s) as u32, (ty * s) as u32);
        let t = Instant::now();
        d.move_to(tx, ty).await?;
        let seen = loop {
            if let Some(f) = d.latest.lock().unwrap().as_ref() {
                if f.at > t && f.differs_near(&reference, px, py, 12) {
                    break Some(f.at.duration_since(t));
                }
            }
            if t.elapsed() > Duration::from_secs(2) {
                break None;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        };
        println!("move {k} to logical ({tx:.0}, {ty:.0}): {}", seen.map_or("cursor NOT seen there within 2 s".into(), |l| format!("cursor seen after {l:?}")));
        if let Some(l) = seen {
            hits.push(l);
        }
    }
    println!("move → cursor visible: {}/5 seen{}", hits.len(), if hits.is_empty() { String::new() } else { hits.sort(); format!(", p50 {:?}", hits[hits.len() / 2]) });

    tokio::time::sleep(Duration::from_millis(200)).await;
    {
        let g = d.latest.lock().unwrap();
        let f = g.as_ref().context("no frame to save")?;
        let age = f.at.elapsed();
        let out = std::path::Path::new("out");
        std::fs::create_dir_all(out)?;
        image::save_buffer(out.join("frame.png"), &f.to_rgba(), f.width, f.height, image::ColorType::Rgba8)?;
        println!(
            "frame {}x{} physical (scale {:.2}), {:?} old, saved to out/frame.png (pointer should be at the centre)",
            f.width,
            f.height,
            f.width as f64 / w.max(1.0),
            age
        );
    }

    if args.first().map(String::as_str) == Some("--click") {
        let x: f64 = args.get(1).context("--click X Y")?.parse()?;
        let y: f64 = args.get(2).context("--click X Y")?.parse()?;
        let t = Instant::now();
        d.click(x, y, Click::Left).await?;
        println!("clicked at logical ({x}, {y}) in {:?}", t.elapsed());
    }
    Ok(())
}

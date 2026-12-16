//! Question 1: can Rust see and click on GNOME Wayland?
//! One RemoteDesktop + ScreenCast portal session: PipeWire frames in, pointer and keys out.

use std::os::fd::OwnedFd;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use ashpd::desktop::remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions};
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use pipewire as pw;
use pw::spa;

const BTN_LEFT: i32 = 0x110; // evdev

/// The newest frame from the stream, tightly packed RGBA.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub at: Instant,
}

pub type Latest = Arc<Mutex<Option<Frame>>>;

pub struct Desktop {
    rd: RemoteDesktop,
    session: Session<RemoteDesktop>,
    pub node: u32,
    /// Stream size in logical pixels, the space pointer coordinates use.
    pub logical: (i32, i32),
    pub latest: Latest,
    pub frames: Arc<Mutex<u64>>,
}

fn token_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(Into::into)
        .unwrap_or_else(|| std::path::PathBuf::from(std::env::var("HOME").unwrap()).join(".local/state"));
    base.join("paraglide/portal-restore-token")
}

impl Desktop {
    pub async fn open() -> Result<Self> {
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
                .set_cursor_mode(CursorMode::EMBEDDED)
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
        let (l, f) = (latest.clone(), frames.clone());
        std::thread::spawn(move || {
            if let Err(e) = run_stream(fd, node, l, f) {
                eprintln!("pipewire: {e:#}");
            }
        });
        Ok(Self { rd, session, node, logical, latest, frames })
    }

    pub async fn move_to(&self, x: f64, y: f64) -> Result<()> {
        Ok(self.rd.notify_pointer_motion_absolute(&self.session, self.node, x, y, Default::default()).await?)
    }

    pub async fn click(&self, x: f64, y: f64) -> Result<()> {
        self.move_to(x, y).await?;
        self.rd.notify_pointer_button(&self.session, BTN_LEFT, KeyState::Pressed, Default::default()).await?;
        self.rd.notify_pointer_button(&self.session, BTN_LEFT, KeyState::Released, Default::default()).await?;
        Ok(())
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

fn run_stream(fd: OwnedFd, node: u32, latest: Latest, frames: Arc<Mutex<u64>>) -> Result<()> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_fd_rc(fd, None)?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "paraglide-poc",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )?;

    let _listener = stream
        .add_local_listener_with_user_data(spa::param::video::VideoInfoRaw::default())
        .param_changed(|_, info, id, param| {
            if let Some(param) = param {
                if id == spa::param::ParamType::Format.as_raw() {
                    let _ = info.parse(param);
                }
            }
        })
        .process(move |stream, info| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else { return };
            let (w, h) = (info.size().width, info.size().height);
            let stride = d.chunk().stride().max(0) as usize;
            let size = d.chunk().size() as usize;
            let Some(bytes) = d.data() else { return }; // dmabuf without mapping: skip
            if w == 0 || size == 0 || stride < w as usize * 4 {
                return;
            }
            let bgr = matches!(info.format(), spa::param::video::VideoFormat::BGRx | spa::param::video::VideoFormat::BGRA);
            let mut rgba = Vec::with_capacity((w * h * 4) as usize);
            for row in bytes[..size].chunks(stride).take(h as usize) {
                for px in row[..w as usize * 4].chunks_exact(4) {
                    if bgr {
                        rgba.extend_from_slice(&[px[2], px[1], px[0], 255]);
                    } else {
                        rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
                    }
                }
            }
            *latest.lock().unwrap() = Some(Frame { width: w, height: h, rgba, at: Instant::now() });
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

/// `portal [--move] [--click X Y]`: open the session, report frame timing, save one frame,
/// optionally move the pointer (harmless) or click at logical X Y.
pub async fn selftest(args: &[String]) -> Result<()> {
    let t0 = Instant::now();
    let d = Desktop::open().await.context("portal session (approve the GNOME dialog the first time)")?;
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

    // Input-to-pixels: move far, then time until a frame newer than the move arrives.
    let t3 = Instant::now();
    d.move_to(w / 4.0, h / 4.0).await?;
    loop {
        if d.latest.lock().unwrap().as_ref().is_some_and(|f| f.at > t3) {
            break;
        }
        if t3.elapsed() > Duration::from_secs(2) {
            println!("no frame after the move within 2 s");
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    println!("move → next frame: {:?}", t3.elapsed());

    {
        let g = d.latest.lock().unwrap();
        let f = g.as_ref().unwrap();
        let age = f.at.elapsed();
        let out = std::path::Path::new("out");
        std::fs::create_dir_all(out)?;
        image::save_buffer(out.join("frame.png"), &f.rgba, f.width, f.height, image::ColorType::Rgba8)?;
        println!(
            "frame {}x{} physical (scale {:.2}), {:?} old, saved to poc/out/frame.png",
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
        d.click(x, y).await?;
        println!("clicked at logical ({x}, {y}) in {:?}", t.elapsed());
    }
    Ok(())
}

//! `paraglide ui [--live] [run options]`: the app window. A native window with a web view
//! (ui.html) over the same agent as `run`: every session log event is forwarded to the page, and
//! the page sends back typed requests and Allow/Skip answers.

pub mod bridge;
pub mod doctor;
pub mod settings;

use std::sync::atomic::Ordering;

use serde_json::{json, Value};
use tao::dpi::{LogicalPosition, LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon, WindowBuilder};
use wry::WebViewBuilder;

const PAGE: &str = include_str!("ui.html");
const LOGO_SVG: &str = include_str!("../../assets/logo.svg");
const CURSOR: &str = include_str!("cursor.html");
const ICON_PNG: &[u8] = include_bytes!("../../assets/icon-256.png");

pub fn main(args: Vec<String>) -> anyhow::Result<()> {
    // GNOME on Wayland lets no window keep itself on top or choose where it goes, and the live
    // overlay needs both: use XWayland when it is there.
    #[cfg(target_os = "linux")]
    gdk::set_allowed_backends("x11,wayland");
    let event_loop = EventLoopBuilder::<Value>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Agent events -> the window's event loop -> both pages.
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    let _ = crate::app::bridge::UI.set(tx);
    let p = proxy.clone();
    std::thread::spawn(move || {
        for v in rx {
            if p.send_event(v).is_err() {
                break;
            }
        }
    });
    let live = args.iter().any(|a| a == "--live");
    crate::app::bridge::ui_send(json!({"event": "mode", "live": live}));
    // The agent runs on its own thread and runtime; the window needs the main thread.
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        if let Err(e) = rt.block_on(crate::agent::run(&args)) {
            crate::app::bridge::ui_send(json!({"event": "fatal", "error": format!("{e:#}")}));
        }
    });

    let icon = image::load_from_memory(ICON_PNG)?.to_rgba8();
    let (w, h) = icon.dimensions();
    let window = WindowBuilder::new()
        .with_title("Paraglide")
        .with_inner_size(LogicalSize::new(1280.0, 820.0))
        .with_min_inner_size(LogicalSize::new(760.0, 520.0))
        .with_maximized(true)
        .with_decorations(false) // the page draws its own title bar and window buttons
        .with_window_icon(Icon::from_rgba(icon.into_raw(), w, h).ok())
        .build(&event_loop)?;

    // The live overlay: while the agent works the window is minimized and this floating dock at the
    // top of the screen shows what it hears and does. It never takes focus and clicks go through it.
    // Sizes include a 10 px margin for the dock's shadow.
    let (hud_size, ask_size) = (LogicalSize::new(540.0, 92.0), LogicalSize::new(540.0, 196.0));
    let hud = {
        #[cfg(target_os = "linux")]
        use tao::platform::unix::WindowBuilderExtUnix;
        #[cfg(windows)]
        use tao::platform::windows::WindowBuilderExtWindows;
        WindowBuilder::new()
            .with_title("Paraglide overlay")
            .with_inner_size(hud_size)
            .with_resizable(false)
            .with_decorations(false)
            .with_always_on_top(true)
            .with_focused(false)
            .with_focusable(false)
            .with_visible(false)
            .with_skip_taskbar(true)
            .with_transparent(true)
            .build(&event_loop)?
    };
    // Top center, below GNOME's top bar; it grows downward when it asks.
    let place = |hud: &tao::window::Window, main: &tao::window::Window, size: LogicalSize<f64>| {
        hud.set_inner_size(size);
        if let Some(m) = main.current_monitor() {
            let (scale, area, at) = (m.scale_factor(), m.size(), m.position());
            let top = if cfg!(target_os = "linux") { 36.0 } else { 6.0 };
            hud.set_outer_position(PhysicalPosition::new(at.x as f64 + (area.width as f64 - size.width * scale) / 2.0, at.y as f64 + top * scale));
        }
    };
    place(&hud, &window, hud_size);
    let mut asking = false;

    let page = PAGE.replace("%LOGO%", LOGO_SVG);
    let ipc = |p: tao::event_loop::EventLoopProxy<Value>, who: &'static str| {
        move |req: wry::http::Request<String>| {
            let Ok(msg) = serde_json::from_str::<Value>(req.body()) else { return };
            match msg["type"].as_str() {
                Some("send") => crate::app::bridge::send_typed(msg["text"].as_str().unwrap_or_default().to_string()),
                Some("settings") => {
                    std::thread::spawn(move || crate::app::settings::apply(&msg));
                }
                Some(t @ ("ready" | "drag" | "close" | "minimize" | "maximize")) => {
                    let _ = p.send_event(json!({"event": format!("__{t}"), "from": who}));
                }
                _ => {}
            }
        }
    };
    // Paraglide's own pointer, shown where it is about to click; clicks go through it.
    let cursor = {
        #[cfg(target_os = "linux")]
        use tao::platform::unix::WindowBuilderExtUnix;
        #[cfg(windows)]
        use tao::platform::windows::WindowBuilderExtWindows;
        WindowBuilder::new()
            .with_title("Paraglide pointer")
            .with_inner_size(LogicalSize::new(300.0, 80.0))
            .with_resizable(false)
            .with_decorations(false)
            .with_always_on_top(true)
            .with_focused(false)
            .with_focusable(false)
            .with_visible(false)
            .with_skip_taskbar(true)
            .with_transparent(true)
            .build(&event_loop)?
    };
    let mut cursor_shown = false;
    let cursor_view = WebViewBuilder::new().with_html(CURSOR).with_transparent(true);
    let main_view = WebViewBuilder::new().with_html(page.clone()).with_ipc_handler(ipc(proxy.clone(), "main"));
    let hud_view = WebViewBuilder::new().with_html(page).with_transparent(true).with_initialization_script("window.HUD = true;").with_ipc_handler(ipc(proxy.clone(), "hud"));
    #[cfg(target_os = "linux")]
    let (webview, hud_webview, cursor_webview) = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        (main_view.build_gtk(window.default_vbox().expect("gtk window"))?, hud_view.build_gtk(hud.default_vbox().expect("gtk window"))?, cursor_view.build_gtk(cursor.default_vbox().expect("gtk window"))?)
    };
    #[cfg(not(target_os = "linux"))]
    let (webview, hud_webview, cursor_webview) = (main_view.build(&window)?, hud_view.build(&hud)?, cursor_view.build(&cursor)?);

    crate::app::bridge::WINDOW_UP.store(true, Ordering::Relaxed);
    // Every event goes to both pages; a page that loads late gets all of them first.
    let mut history: Vec<String> = Vec::new();
    let (mut main_ready, mut hud_ready) = (false, false);
    let send = |view: &wry::WebView, e: &str| {
        let _ = view.evaluate_script(&format!("pg.on({e})"));
    };
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(v) if v["event"] == "__ready" => {
                let (view, ready) = if v["from"] == "hud" { (&hud_webview, &mut hud_ready) } else { (&webview, &mut main_ready) };
                for e in &history {
                    send(view, e);
                }
                *ready = true;
            }
            Event::UserEvent(v) if v["event"] == "__drag" => {
                let _ = window.drag_window();
            }
            Event::UserEvent(v) if v["event"] == "__close" => *flow = ControlFlow::Exit,
            Event::UserEvent(v) if v["event"] == "__minimize" => window.set_minimized(true),
            Event::UserEvent(v) if v["event"] == "__maximize" => window.set_maximized(!window.is_maximized()),
            // The pointer glides to (x, y), the spot about to be clicked: its tip is 20 px into the window.
            Event::UserEvent(v) if v["event"] == "__cursor" => {
                let (x, y) = (v["x"].as_f64().unwrap_or_default(), v["y"].as_f64().unwrap_or_default());
                cursor.set_outer_position(LogicalPosition::new(x - 20.0, y - 20.0));
                if !cursor_shown {
                    cursor_shown = true;
                    cursor.set_visible(true);
                    cursor.set_always_on_top(true);
                    let _ = cursor.set_ignore_cursor_events(true);
                }
                let label = serde_json::to_string(v["label"].as_str().unwrap_or_default()).unwrap_or_default();
                let _ = cursor_webview.evaluate_script(&format!("at({label}, {})", v["click"] == true));
            }
            // The agent is about to work on the desktop: out of the way, overlay on.
            Event::UserEvent(v) if v["event"] == "__hide" => {
                window.set_minimized(true);
                hud.set_visible(true);
                hud.set_always_on_top(true);
                let _ = hud.set_ignore_cursor_events(true); // only once it is on screen (tao needs its GDK window)
            }
            Event::UserEvent(v) => {
                // A risky step waits for Allow/Skip. With the window minimized the overlay asks:
                // it grows and takes clicks until the answer comes.
                if v["event"] == "ask" && !crate::app::bridge::WINDOW_UP.load(Ordering::Relaxed) {
                    asking = true;
                    place(&hud, &window, ask_size);
                    hud.set_visible(true);
                    let _ = hud.set_ignore_cursor_events(false);
                }
                // The pointer shows what happens next; it fades out by itself after done or an error.
                if cursor_shown {
                    let state = match v["event"].as_str() {
                        Some("action") => Some(("thinking", "Looking…")),
                        Some("ask") => Some(("paused", "Waiting for your OK")),
                        Some("end") => {
                            cursor_shown = false;
                            Some(match v["how"].as_str() {
                                // Showing them how: keep pointing (its label stays) for a while.
                                Some("done") if v["route"] == "guide" => ("guide", ""),
                                Some("done") => ("done", "Done"),
                                Some("kill_switch") => ("error", "Stopped: you took over"),
                                Some("interrupted") => ("error", "Stopped"),
                                _ => ("error", "Didn’t finish"),
                            })
                        }
                        _ => None,
                    };
                    if let Some((s, label)) = state {
                        let _ = cursor_webview.evaluate_script(&format!("state('{s}', '{label}')"));
                    }
                }
                if asking && (v["event"] == "action" || v["event"] == "end") {
                    asking = false;
                    place(&hud, &window, hud_size);
                    let _ = hud.set_ignore_cursor_events(true);
                }
                let e = v.to_string();
                if main_ready {
                    send(&webview, &e);
                }
                if hud_ready {
                    send(&hud_webview, &e);
                }
                history.push(e);
            }
            Event::WindowEvent { window_id, event: WindowEvent::Focused(true), .. } if window_id == window.id() => {
                hud.set_visible(false);
                cursor.set_visible(false);
                cursor_shown = false;
                crate::app::bridge::WINDOW_UP.store(true, Ordering::Relaxed);
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } if window_id == window.id() => *flow = ControlFlow::Exit,
            _ => {}
        }
    })
}

//! `paraglide ui [--live] [run options]`: the app window. A native window with a web view
//! (ui.html) over the same agent as `run`: every session log event is forwarded to the page, and
//! the page sends back typed requests and Allow/Skip answers.

use std::sync::atomic::Ordering;

use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon, WindowBuilder};
use wry::WebViewBuilder;

const PAGE: &str = include_str!("ui.html");
const LOGO_SVG: &str = include_str!("../assets/logo.svg");
const ICON_PNG: &[u8] = include_bytes!("../assets/icon-256.png");

pub fn main(args: Vec<String>) -> anyhow::Result<()> {
    let event_loop = EventLoopBuilder::<Value>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Agent events -> the window's event loop -> the page.
    let (tx, rx) = std::sync::mpsc::channel::<Value>();
    let _ = crate::run::UI.set(tx);
    let p = proxy.clone();
    std::thread::spawn(move || {
        for v in rx {
            if p.send_event(v).is_err() {
                break;
            }
        }
    });
    let live = args.iter().any(|a| a == "--live");
    crate::run::ui_send(json!({"event": "mode", "live": live}));
    // The agent runs on its own thread and runtime; the window needs the main thread.
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        if let Err(e) = rt.block_on(crate::run::run(&args)) {
            crate::run::ui_send(json!({"event": "fatal", "error": format!("{e:#}")}));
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

    let ready = proxy.clone();
    let builder = WebViewBuilder::new()
        .with_html(PAGE.replace("%LOGO%", LOGO_SVG))
        .with_ipc_handler(move |req| {
            let Ok(msg) = serde_json::from_str::<Value>(req.body()) else { return };
            match msg["type"].as_str() {
                Some("send") => crate::run::send_typed(msg["text"].as_str().unwrap_or_default().to_string()),
                Some(t @ ("ready" | "drag" | "close" | "minimize" | "maximize")) => {
                    let _ = ready.send_event(json!({"event": format!("__{t}")}));
                }
                _ => {}
            }
        });
    #[cfg(target_os = "linux")]
    let webview = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        builder.build_gtk(window.default_vbox().expect("gtk window"))?
    };
    #[cfg(not(target_os = "linux"))]
    let webview = builder.build(&window)?;

    crate::run::WINDOW_UP.store(true, Ordering::Relaxed);
    // Events that arrive before the page has loaded wait here.
    let mut queue: Option<Vec<Value>> = Some(Vec::new());
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(v) if v["event"] == "__ready" => {
                for e in queue.take().unwrap_or_default() {
                    let _ = webview.evaluate_script(&format!("pg.on({e})"));
                }
            }
            Event::UserEvent(v) if v["event"] == "__drag" => {
                let _ = window.drag_window();
            }
            Event::UserEvent(v) if v["event"] == "__close" => *flow = ControlFlow::Exit,
            Event::UserEvent(v) if v["event"] == "__minimize" || v["event"] == "__hide" => window.set_minimized(true),
            Event::UserEvent(v) if v["event"] == "__maximize" => window.set_maximized(!window.is_maximized()),
            // A risky step waits for Allow/Skip: bring the window back for it.
            Event::UserEvent(v) if v["event"] == "ask" => {
                window.set_minimized(false);
                window.set_focus();
                crate::run::WINDOW_UP.store(true, Ordering::Relaxed);
                let _ = webview.evaluate_script(&format!("pg.on({v})"));
            }
            Event::WindowEvent { event: WindowEvent::Focused(true), .. } => crate::run::WINDOW_UP.store(true, Ordering::Relaxed),
            Event::UserEvent(v) => match &mut queue {
                Some(q) => q.push(v),
                None => {
                    let _ = webview.evaluate_script(&format!("pg.on({v})"));
                }
            },
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => *flow = ControlFlow::Exit,
            _ => {}
        }
    })
}

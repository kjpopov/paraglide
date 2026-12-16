//! `paraglide-poc ui [--live] [run options]`: a small window over the same agent as `run`.
//! It shows what you say as you say it, each request with its steps and result, asks for your yes
//! on risky steps, and takes typed requests. Everything it shows comes from the session log events.

use eframe::egui::{self, Color32, RichText};
use serde_json::Value;
use std::sync::mpsc::Receiver;
use std::time::Duration;

const INDIGO: Color32 = Color32::from_rgb(0x5A, 0x5F, 0xD8); // the logo's navy, lifted for a dark window
const ORANGE: Color32 = Color32::from_rgb(0xFF, 0x6B, 0x00);
const GREEN: Color32 = Color32::from_rgb(0x3C, 0xB3, 0x71);
const RED: Color32 = Color32::from_rgb(0xE0, 0x4F, 0x4F);
const LOGO: &[u8] = include_bytes!("../../assets/icon-256.png");

pub fn main(args: Vec<String>) -> anyhow::Result<()> {
    let (tx, rx) = std::sync::mpsc::channel();
    let _ = crate::run::UI.set(tx);
    let live = args.iter().any(|a| a == "--live");
    // The agent runs on its own thread and runtime; the window needs the main thread.
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        if let Err(e) = rt.block_on(crate::run::run(&args)) {
            crate::run::ui_send(serde_json::json!({"event": "fatal", "error": format!("{e:#}")}));
        }
    });
    let logo = image::load_from_memory(LOGO)?.to_rgba8();
    let icon = egui::IconData { width: logo.width(), height: logo.height(), rgba: logo.clone().into_raw() };
    let viewport = egui::ViewportBuilder::default()
        .with_title("Paraglide")
        .with_app_id("paraglide")
        .with_inner_size([420.0, 620.0])
        .with_always_on_top()
        .with_icon(icon);
    eframe::run_native(
        "Paraglide",
        eframe::NativeOptions { viewport, ..Default::default() },
        Box::new(move |cc| {
            let img = egui::ColorImage::from_rgba_unmultiplied([logo.width() as usize, logo.height() as usize], &logo);
            let logo = cc.egui_ctx.load_texture("logo", img, Default::default());
            Ok(Box::new(App { rx: Some(rx), live, logo: Some(logo), ..Default::default() }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("window: {e}"))
}

#[derive(Default)]
struct Req {
    id: u32,
    said: String,
    route: String,
    how: String,
    steps: Vec<(String, bool)>, // (step, failed)
    summary: String,
    total_ms: u64,
    unsure: bool, // the done-check doubts it
}

#[derive(Default)]
struct App {
    rx: Option<Receiver<Value>>,
    live: bool,
    logo: Option<egui::TextureHandle>,
    ready: bool,
    mic: Option<bool>,
    planner: String,
    partial: String,
    held: String,
    ask: Option<String>,
    reqs: Vec<Req>,
    fatal: Option<String>,
    input: String,
    shot_asked: bool,
}

impl App {
    fn req(&mut self, id: u32) -> &mut Req {
        if self.reqs.last().is_none_or(|r| r.id != id) {
            self.reqs.push(Req { id, ..Default::default() });
        }
        self.reqs.last_mut().unwrap()
    }

    fn on(&mut self, e: Value) {
        let s = |k: &str| e[k].as_str().unwrap_or_default().to_string();
        let id = e["req"].as_u64().unwrap_or(0) as u32;
        match e["event"].as_str().unwrap_or_default() {
            "session" => (self.ready, self.planner) = (true, s("planner")),
            "mic" => self.mic = e["signal"].as_bool(),
            "partial" => self.partial = s("text"),
            "held" => (self.held, self.partial) = (s("text"), String::new()),
            "heard" | "typed" => {
                (self.partial, self.held) = (String::new(), String::new());
                self.req(id).said = s("text");
            }
            "ask" => self.ask = Some(s("line")),
            "action" => {
                self.ask = None;
                let failed = !e["error"].is_null() || e["confirmed"] == Value::Bool(false);
                // A fast-path "step" is the request itself: show the command it became instead.
                let (line, cmd) = (s("line"), s("cmd"));
                let r = self.req(id);
                let step = if line == r.said { cmd } else { line };
                r.steps.push((step, failed));
            }
            "end" => {
                self.ask = None;
                let r = self.req(id);
                if r.said.is_empty() {
                    r.said = s("request");
                }
                (r.route, r.how, r.summary) = (s("route"), s("how"), s("summary"));
                r.total_ms = e["total_ms"].as_u64().unwrap_or(0);
            }
            "done_check" if e["done"] == Value::Bool(false) => {
                let req = s("for");
                if let Some(r) = self.reqs.iter_mut().rev().find(|r| r.said == req) {
                    r.unsure = true;
                }
            }
            "error" => self.req(id).summary = format!("error: {}", s("error")),
            "fatal" => self.fatal = Some(s("error")),
            _ => {}
        }
    }

    fn send(&mut self, text: String) {
        if !text.trim().is_empty() {
            crate::run::send_typed(text);
        }
    }
}

fn chip(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::new().fill(color.gamma_multiply(0.18)).corner_radius(8).inner_margin(egui::Margin::symmetric(7, 2)).show(ui, |ui| {
        ui.label(RichText::new(text).small().color(color));
    });
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let rx = self.rx.take();
        if let Some(rx) = &rx {
            while let Ok(e) = rx.try_recv() {
                self.on(e);
            }
        }
        self.rx = rx;
        if let Ok(path) = std::env::var("PARAGLIDE_UI_SHOT") {
            if ctx.input(|i| i.time) > 8.0 && !self.shot_asked {
                self.shot_asked = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            }
            let shot = ctx.input(|i| i.events.iter().find_map(|e| if let egui::Event::Screenshot { image, .. } = e { Some(image.clone()) } else { None }));
            if let Some(img) = shot {
                let [w, h] = img.size;
                let rgba: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_array()).collect();
                let _ = image::RgbaImage::from_raw(w as u32, h as u32, rgba).map(|i| i.save(&path));
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        ctx.request_repaint_after(Duration::from_millis(80)); // ponytail: poll at ~12 fps; wake from the agent thread if it matters

        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if let Some(t) = &self.logo {
                    ui.add(egui::Image::new(t).fit_to_exact_size(egui::vec2(28.0, 28.0)));
                }
                ui.heading(RichText::new("Paraglide").strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.live { chip(ui, "LIVE", ORANGE) } else { chip(ui, "DRY-RUN", Color32::GRAY) }
                    match self.mic {
                        Some(true) => chip(ui, "mic on", GREEN),
                        Some(false) => chip(ui, "mic silent", RED),
                        None => chip(ui, "starting…", Color32::GRAY),
                    }
                });
            });
            ui.add_space(4.0);
        });

        egui::TopBottomPanel::bottom("bottom").show(ctx, |ui| {
            ui.add_space(6.0);
            if let Some(line) = self.ask.clone() {
                egui::Frame::new().fill(ORANGE.gamma_multiply(0.2)).corner_radius(8).inner_margin(8).show(ui, |ui| {
                    ui.label(RichText::new("Allow this step?").strong().color(ORANGE));
                    ui.monospace(&line);
                    ui.horizontal(|ui| {
                        if ui.button(RichText::new("  Yes  ").strong()).clicked() {
                            self.send("y".into());
                        }
                        if ui.button("Skip").clicked() {
                            self.send("n".into());
                        }
                        ui.label(RichText::new("or say \"yes\"").weak().small());
                    });
                });
                ui.add_space(6.0);
            }
            ui.horizontal(|ui| {
                let field = ui.add_sized([ui.available_width() - 56.0, 28.0], egui::TextEdit::singleline(&mut self.input).hint_text("Speak, or type a request…"));
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (ui.add_sized([48.0, 28.0], egui::Button::new("Go").fill(INDIGO)).clicked() || enter) && !self.input.is_empty() {
                    let text = std::mem::take(&mut self.input);
                    self.send(text);
                    field.request_focus();
                }
            });
            ui.label(RichText::new("Stop: move the mouse into any screen corner.").weak().small());
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Some(err) = &self.fatal {
                ui.colored_label(RED, format!("Could not start: {err}"));
                return;
            }
            if !self.ready {
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    ui.spinner();
                    ui.label("Loading speech-to-text and asking for screen access…");
                });
                return;
            }
            egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink(false).show(ui, |ui| {
                if self.reqs.is_empty() {
                    ui.add_space(30.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("Just speak.").size(20.0));
                        ui.label(RichText::new("\"open firefox and search for cats\" · \"scroll down\" · \"what is the latest DeepSeek model\"").weak());
                        ui.label(RichText::new(format!("planner: {}", self.planner)).weak().small());
                    });
                }
                for r in &self.reqs {
                    egui::Frame::group(ui.style()).corner_radius(10).inner_margin(10).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(&r.said).strong().size(15.0));
                            let route = match r.route.as_str() {
                                "fast_path" => Some(("instant", GREEN)),
                                "learned" => Some(("learned", INDIGO)),
                                "agent" => Some(("agent", Color32::GRAY)),
                                _ => None,
                            };
                            if let Some((t, c)) = route {
                                chip(ui, t, c);
                            }
                        });
                        for (step, failed) in &r.steps {
                            ui.label(RichText::new(format!("· {step}")).monospace().small().color(if *failed { RED } else { Color32::LIGHT_GRAY }));
                        }
                        if !r.summary.is_empty() {
                            ui.label(&r.summary);
                        }
                        if r.how.is_empty() {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(RichText::new("working…").weak());
                            });
                        } else {
                            let (text, color) = match r.how.as_str() {
                                "done" if r.unsure => ("done? the screen doesn't clearly show it", ORANGE),
                                "done" => ("done", GREEN),
                                "interrupted" => ("interrupted", Color32::GRAY),
                                "dry_run" => ("dry-run: shown, not done", Color32::GRAY),
                                other => (other, RED),
                            };
                            ui.label(RichText::new(format!("{text} · {:.1} s", r.total_ms as f64 / 1000.0)).small().color(color));
                        }
                    });
                    ui.add_space(6.0);
                }
                if !self.held.is_empty() {
                    ui.label(RichText::new(format!("{} …waiting for the rest", self.held)).italics().weak());
                } else if !self.partial.is_empty() {
                    ui.label(RichText::new(format!("hearing: {}", self.partial)).italics().color(ORANGE));
                }
            });
        });
    }
}

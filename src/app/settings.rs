//! Settings from the window's panel. Spoken replies and the language are kept in
//! `<state>/settings.json` (environment variables still win). The mode is for this session only:
//! every start begins in dry run unless `--live` is given. The model key goes to the system
//! keyring on Linux and the user environment on Windows, never into a file of ours or a log.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::platform::state_dir;

/// Live (really clicks and types) or dry run, for this session.
pub static LIVE: AtomicBool = AtomicBool::new(false);
/// Push-to-talk is on: the mic only hears you while the talk key is held.
pub static PTT: AtomicBool = AtomicBool::new(false);
/// The talk key is down (Ctrl+Space on Linux, Right Ctrl on Windows).
pub static HELD: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    speak: bool,
    #[serde(default)]
    language: String,
    /// Risky steps: 0 = always wait for Allow; N = do it after N seconds unless cancelled.
    #[serde(default)]
    countdown: u64,
    #[serde(default)]
    push_to_talk: bool,
}

fn saved() -> &'static Mutex<Saved> {
    static S: OnceLock<Mutex<Saved>> = OnceLock::new();
    S.get_or_init(|| {
        let s = std::fs::read_to_string(state_dir().join("settings.json")).ok().and_then(|s| serde_json::from_str(&s).ok());
        Mutex::new(s.unwrap_or_default())
    })
}

fn env(var: &str) -> Option<String> {
    std::env::var(var).ok().map(|v| v.trim().to_lowercase()).filter(|v| !v.is_empty())
}

/// Speak replies aloud (PARAGLIDE_SPEAK=1, or the panel).
pub fn speak() -> bool {
    env("PARAGLIDE_SPEAK").map_or_else(|| saved().lock().unwrap().speak, |v| v != "0")
}

/// The language they speak (PARAGLIDE_LANGUAGE, or the panel): an ISO 639-1 code, "auto", or "en".
pub fn language() -> String {
    env("PARAGLIDE_LANGUAGE").or_else(|| Some(saved().lock().unwrap().language.clone()).filter(|l| !l.is_empty())).unwrap_or_else(|| "en".into())
}

/// Seconds before a risky step goes ahead by itself (0: it waits for your Allow).
pub fn countdown() -> u64 {
    saved().lock().unwrap().countdown
}

/// Apply push-to-talk (PARAGLIDE_PUSH_TO_TALK=1, or the panel); start the key watcher the first time.
fn set_push_to_talk() {
    let on = env("PARAGLIDE_PUSH_TO_TALK").map_or_else(|| saved().lock().unwrap().push_to_talk, |v| v != "0");
    PTT.store(on, Ordering::Relaxed);
    static WATCH: std::sync::Once = std::sync::Once::new();
    if on {
        WATCH.call_once(|| crate::platform::Desktop::watch_talk_key(&HELD));
    }
}

/// At startup: settings that act on their own.
pub fn init() {
    set_push_to_talk();
}

/// Providers whose key the panel can take. OpenRouter is the one Paraglide needs by default.
const PROVIDERS: [&str; 6] = ["openrouter", "groq", "gemini", "cerebras", "openai", "anthropic"];

/// The panel's view of the settings.
pub fn snapshot() -> Value {
    let keys: serde_json::Map<String, Value> = PROVIDERS.iter().map(|p| (p.to_string(), crate::llm::key(p).is_ok().into())).collect();
    json!({"event": "settings", "has_key": keys["openrouter"], "keys": keys, "speak": speak(), "language": language(),
           "countdown": countdown(), "push_to_talk": PTT.load(Ordering::Relaxed), "live": LIVE.load(Ordering::Relaxed)})
}

/// Save from the panel: `{key?, live, speak, language}`.
pub fn apply(m: &Value) {
    if let Some(k) = m["key"].as_str().map(str::trim).filter(|k| !k.is_empty()) {
        let provider = m["provider"].as_str().unwrap_or("openrouter");
        let stored = if PROVIDERS.contains(&provider) { crate::llm::store_key(provider, k) } else { Err(anyhow::anyhow!("unknown provider {provider}")) };
        if let Err(e) = stored {
            crate::app::bridge::ui_send(json!({"event": "settings_error", "error": format!("{e:#}")}));
        }
    }
    {
        let mut s = saved().lock().unwrap();
        if let Some(v) = m["speak"].as_bool() {
            s.speak = v;
        }
        if let Some(n) = m["countdown"].as_u64() {
            s.countdown = n.min(60);
        }
        if let Some(v) = m["push_to_talk"].as_bool() {
            s.push_to_talk = v;
        }
        if let Some(l) = m["language"].as_str() {
            s.language = l.trim().to_lowercase();
        }
        let _ = std::fs::create_dir_all(state_dir());
        let _ = std::fs::write(state_dir().join("settings.json"), serde_json::to_string_pretty(&*s).unwrap_or_default());
    }
    set_push_to_talk();
    if let Some(live) = m["live"].as_bool() {
        LIVE.store(live, Ordering::Relaxed);
        crate::app::bridge::ui_send(json!({"event": "mode", "live": live}));
    }
    crate::app::bridge::ui_send(snapshot());
}

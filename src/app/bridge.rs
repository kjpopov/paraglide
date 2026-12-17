//! Between the agent and the window: events go to the window, typed requests come back.

use std::sync::atomic::AtomicBool;

use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::voice::Event;

/// The window (`ui`), when there is one: it receives every logged event, and sends typed requests.
// ponytail: process-wide, one session per process; pass handles if there are ever two.
pub static UI: std::sync::OnceLock<std::sync::mpsc::Sender<Value>> = std::sync::OnceLock::new();
pub(crate) static TYPED: std::sync::OnceLock<UnboundedSender<Event>> = std::sync::OnceLock::new();

/// The app window is up (it fills the screen). The agent minimizes it before looking at or acting
/// on the desktop; the window sets this again when it gets focus.
pub static WINDOW_UP: AtomicBool = AtomicBool::new(false);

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

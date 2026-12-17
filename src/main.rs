//! Paraglide: talk to your computer and it does it. `paraglide ui` opens the app; the other
//! subcommands are the measurements behind bench/RESULTS.md.

mod agent; // understands requests and acts on the screen
mod app; // the window, the dock and pointer, settings, doctor
mod bench; // the measurements behind bench/RESULTS.md
mod llm; // model providers (OpenAI-compatible)
mod platform; // screen, mouse and keys: Linux portal, Windows
mod voice; // mic, voice activity, Whisper, spoken replies

use std::time::Duration;

use anyhow::{bail, Result};

use bench::{accuracy, latency, routing};

#[tokio::main]
async fn main() -> Result<()> {
    // Started from another folder (a shortcut, a terminal elsewhere): work from the folder Paraglide
    // is in, where its models/ and .env are.
    if !std::path::Path::new("models").exists() {
        if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.to_path_buf())) {
            if dir.join("models").exists() || dir.join(".env").exists() {
                let _ = std::env::set_current_dir(dir);
            }
        }
    }
    // Keys: environment first, then the nearest .env (searched upward), then the keyring.
    let _ = dotenvy::dotenv();
    let args: Vec<String> = std::env::args().skip(1).collect();
    // No arguments (a double-click on the downloaded app): the window, in dry run.
    if matches!(args.first().map(String::as_str), Some("ui") | None) {
        // The window takes this (main) thread; the agent gets its own runtime.
        return tokio::task::block_in_place(|| app::main(args.iter().skip(1).cloned().collect()));
    }
    match args.first().map(String::as_str) {
        #[cfg(target_os = "linux")]
        Some("portal") => platform::linux::selftest(&args[1..]).await,
        Some("accuracy") => accuracy::run(&args[1..]).await,
        Some("latency") => latency::run(&args[1..]).await,
        Some("run") => agent::run(&args[1..]).await,
        Some("stats") => agent::memory::stats(),
        Some("doctor") => app::doctor::run().await,
        Some("agent-replay") => agent::agent_replay(&args[1..]).await,
        Some("routing") => routing::run(&args[1..]).await,
        Some("understand-bench") => agent::understand::bench(&args[1..]).await,
        Some("verify-bench") => agent::verify::bench(&args[1..]).await,
        Some("stt-bench") => latency::stt_bench(&args[1..]),
        Some("split") => latency::split(&args[1..]),
        Some("models") => {
            for id in llm::Client::new()?.models(args.get(1).map_or("groq", String::as_str)).await? {
                println!("{id}");
            }
            Ok(())
        }
        _ => bail!("usage: paraglide ui [--live] | doctor | run [--live] [--planner vendor:model] [--whisper base|small] | stats | portal [--click X Y] | accuracy vendor:model ... | latency [--stt a,b] [--planner a,b] [--endpoint MS] | split [take.wav] | routing [--llm a,b] [--repeats N] | models vendor"),
    }
}

pub(crate) fn pct(v: &[f64], p: f64) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    v.get(((v.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(f64::NAN)
}

pub(crate) fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

//! Paraglide: talk to your computer and it does it. `paraglide ui` opens the app; the other
//! subcommands are the measurements behind bench/RESULTS.md.

mod bench;
mod memory;
mod run;
mod stt;
mod ui;
mod understand;
mod verify;
mod llm;
mod portal;

use std::time::Duration;

use anyhow::{bail, Result};

use bench::{accuracy, latency, routing};

#[tokio::main]
async fn main() -> Result<()> {
    // Keys: environment first, then the nearest .env (searched upward), then the keyring.
    let _ = dotenvy::dotenv();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("ui") {
        // The window takes this (main) thread; the agent gets its own runtime.
        return tokio::task::block_in_place(|| ui::main(args[1..].to_vec()));
    }
    match args.first().map(String::as_str) {
        Some("portal") => portal::selftest(&args[1..]).await,
        Some("accuracy") => accuracy::run(&args[1..]).await,
        Some("latency") => latency::run(&args[1..]).await,
        Some("run") => run::run(&args[1..]).await,
        Some("stats") => memory::stats(),
        Some("routing") => routing::run(&args[1..]).await,
        Some("understand-bench") => understand::bench(&args[1..]).await,
        Some("verify-bench") => verify::bench(&args[1..]).await,
        Some("stt-bench") => latency::stt_bench(&args[1..]),
        Some("split") => latency::split(&args[1..]),
        Some("models") => {
            for id in llm::Client::new()?.models(args.get(1).map_or("groq", String::as_str)).await? {
                println!("{id}");
            }
            Ok(())
        }
        _ => bail!("usage: paraglide ui [--live] | run [--live] [--planner vendor:model] [--whisper base|small] | stats | portal [--click X Y] | accuracy vendor:model ... | latency [--stt a,b] [--planner a,b] [--endpoint MS] | split [take.wav] | routing [--llm a,b] [--repeats N] | models vendor"),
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

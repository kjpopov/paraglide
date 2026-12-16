//! Paraglide Phase 1 proof of concept. Throwaway quality: it exists to produce
//! numbers for poc/RESULTS.md, not to be shipped.

mod portal;

use anyhow::{bail, Result};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("portal") => portal::selftest(&args[1..]).await,
        _ => bail!("usage: paraglide-poc portal [--move] [--click X Y]"),
    }
}

//! Is the request really done? A second look at the final screen, so the learning loop
//! does not learn from wrong "done" claims ("Let us DeepSeek model" -> a sign-in page, scored done).

use crate::latency::{ms, pct};
use crate::llm::{Client, Spec};
use anyhow::{Context, Result};
use serde_json::json;
use std::time::{Duration, Instant};

pub const JEV: &str = "typesafe/jev-1.14";

/// Ask a checker whether the screen shows the request done. `checker` is "jev" or a planner spec.
pub async fn verify_done(client: &Client, checker: &str, request: &str, summary: &str, jpeg: &[u8]) -> Result<(bool, Duration)> {
    let question = format!(
        "The user asked a computer assistant: \"{request}\". The assistant says it finished: \"{summary}\". \
         Does this screenshot of the screen now show the request done? Judge the request, not the assistant's claim. \
         A wrong page, the wrong search words, a page that is still loading, or a request that makes no sense is not done."
    );
    if checker == "jev" {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
        let state = json!([question, {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}}]);
        let (a, t) = client
            .jev(JEV, state, json!({"done": {"type": "choice", "instructions": "Is the request done on this screen?",
                "criteria": {"yes": "The screen shows the request done.", "no": "It is not done, or done wrong."}}}))
            .await?;
        let c = a["done"]["choice"].as_str().with_context(|| format!("no choice in {a}"))?;
        return Ok((c == "yes", t));
    }
    let spec = Spec::parse(checker)?;
    let r = client.chat(&spec, "Answer with one word: yes or no.", &question, Some(jpeg)).await?;
    Ok((r.text.trim().to_lowercase().starts_with("yes"), r.latency))
}

/// `verify-bench labeled.tsv [--checkers jev,openrouter:...]`: rows of jpeg path, request, summary, yes|no.
pub async fn bench(args: &[String]) -> Result<()> {
    let path = args.first().context("usage: verify-bench labeled.tsv [--checkers a,b]")?;
    let checkers: Vec<String> = args
        .iter()
        .position(|a| a == "--checkers")
        .and_then(|i| args.get(i + 1))
        .map_or("jev,openrouter:google/gemini-3.5-flash-lite".into(), String::clone)
        .split(',')
        .map(str::to_string)
        .collect();
    let rows: Vec<Vec<String>> = std::fs::read_to_string(path)?.lines().map(|l| l.split('\t').map(str::to_string).collect()).collect();
    let client = Client::new()?;
    println!("{} labeled screens ({} done, {} not done)\n", rows.len(), rows.iter().filter(|r| r[3] == "yes").count(), rows.iter().filter(|r| r[3] == "no").count());
    for c in &checkers {
        let (mut right, mut false_yes, mut false_no, mut times) = (0, 0, 0, Vec::<f64>::new());
        for r in &rows {
            let jpeg = std::fs::read(&r[0])?;
            let t = Instant::now();
            let (said, _) = match verify_done(&client, c, &r[1], &r[2], &jpeg).await {
                Ok(v) => v,
                Err(e) => {
                    println!("  {c}: error {e:#}");
                    continue;
                }
            };
            times.push(ms(t.elapsed()));
            let want = r[3] == "yes";
            match (said, want) {
                (a, b) if a == b => right += 1,
                (true, false) => {
                    false_yes += 1;
                    println!("  {c}: said done, wasn't: {:?}", r[1]);
                }
                _ => {
                    false_no += 1;
                    println!("  {c}: said not done, was: {:?}", r[1]);
                }
            }
        }
        times.sort_by(f64::total_cmp);
        println!("{c}: {right}/{} right · missed failures {false_yes} · false alarms {false_no} · p50 {:.0} ms p90 {:.0} ms\n", rows.len(), pct(&times, 0.5), pct(&times, 0.9));
    }
    Ok(())
}

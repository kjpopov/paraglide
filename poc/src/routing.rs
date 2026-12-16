//! Routing benchmark: which way of chaining Jev and an LLM gets the first action right fastest?
//! Text only, using element lists like Phase 2's accessibility tables (bench/routing.json).
//!
//! Each case runs every building block once per repeat over warm connections, then each
//! approach's outcome and latency are computed from those same calls:
//! - llm:    the LLM planner alone
//! - chain:  Jev "one click or more?" -> Jev picks the element, or the LLM plans
//! - greedy: Jev picks an element or "none" in one call -> act, or the LLM plans
//! - race:   greedy's Jev call and the LLM start together; act on Jev's pick if it has one

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::latency::{ms, pct};
use crate::llm::{Client, Spec};

const JEV: &str = "typesafe/jev-1.14";
const PLANNER: &str = "You operate a computer for the user. You see the focused window as a numbered list of its elements. \
Reply with commands, one per line, and nothing else:\nclick #N\ntype #N \"text\"\npress KEY\ndone\n\
Write the commands for the steps you can take on this screen.";

/// First element the LLM's reply acts on (`#N` in its first line that has one).
fn first_target(reply: &str) -> Option<u32> {
    reply.lines().find_map(|l| l.split('#').nth(1)?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok())
}

#[derive(Clone, Copy)]
enum Outcome {
    Click(u32),        // Jev's pick, clicked; the request ends there
    Plan(Option<u32>), // the LLM planned; its first action's element
}

pub async fn run(args: &[String]) -> Result<()> {
    let mut llms = vec!["openrouter:openai/gpt-5.6-luna".to_string(), "openrouter:qwen/qwen3.8-27b+cerebras".to_string()];
    let mut repeats = 2;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--llm" => llms = args[i + 1].split(',').map(String::from).collect(),
            "--repeats" => repeats = args[i + 1].parse()?,
            a => anyhow::bail!("unknown argument {a}"),
        }
        i += 2;
    }
    let llms: Vec<Spec> = llms.iter().map(|s| Spec::parse(s)).collect::<Result<_>>()?;
    let bench: Value = serde_json::from_str(&std::fs::read_to_string("bench/routing.json")?)?;
    let screens = &bench["screens"];
    let cases = bench["cases"].as_array().context("no cases")?;
    let client = Client::new()?;

    // Warm every connection once (not timed).
    client.jev(JEV, "warm up", json!({"q": {"type": "noul", "instructions": "Is this a test?"}})).await?;
    for l in &llms {
        client.chat_stream(l, PLANNER, "Elements:\n#1 button \"OK\"\nUser request: press ok", None, None).await?;
    }

    // rows[approach][llm] = (correct, total, latencies ms, llm calls)
    let names = ["llm", "chain", "greedy", "race"];
    let mut rows = vec![vec![(0u32, 0u32, Vec::<f64>::new(), 0u32); llms.len()]; names.len()];
    let mut by_kind = vec![vec![[(0u32, 0u32); 2]; llms.len()]; names.len()];
    let mut log = String::new();
    for rep in 0..repeats {
        for c in cases {
            let els: Vec<&str> = screens[c["screen"].as_str().unwrap()].as_array().unwrap().iter().map(|e| e.as_str().unwrap()).collect();
            let list: String = els.iter().enumerate().map(|(i, e)| format!("#{} {e}\n", i + 1)).collect();
            let req = c["request"].as_str().unwrap();
            let want: Vec<u32> = c["want"].as_array().unwrap().iter().map(|v| v.as_u64().unwrap() as u32).collect();
            let single = c["kind"] == "single";
            let state = format!("Focused window elements:\n{list}User request: {req}");
            let mut pick: serde_json::Map<String, Value> = els.iter().enumerate().map(|(i, e)| ((i + 1).to_string(), json!(e))).collect();

            let (route, t_route) = client
                .jev(JEV, &state, json!({"route": {"type": "choice", "instructions": "How much work does the user's request need on this screen?",
                    "criteria": {"one": "One click on one listed element fully completes it.",
                                 "more": "It needs typing text, several steps, or something not listed."}}}))
                .await?;
            let (p1, t_pick) = client
                .jev(JEV, &state, json!({"target": {"type": "choice", "instructions": "Which element should be clicked to do the user's request?", "criteria": pick.clone()}}))
                .await?;
            pick.insert("none".into(), json!("No single click on one listed element completes the request: it needs typing, several steps, or something not listed."));
            let (p2, t_greedy) = client
                .jev(JEV, &state, json!({"target": {"type": "choice", "instructions": "Which single element click completes the user's request? Answer none if one click cannot complete it.", "criteria": pick}}))
                .await?;
            let route_one = route["route"]["choice"] == "one";
            let jev_pick: u32 = p1["target"]["choice"].as_str().unwrap_or("0").parse().unwrap_or(0);
            let greedy_pick: Option<u32> = p2["target"]["choice"].as_str().and_then(|s| s.parse().ok());

            for (li, l) in llms.iter().enumerate() {
                let plan = client.chat_stream(l, PLANNER, &format!("Elements:\n{list}User request: {req}"), None, None).await?;
                let (t_llm, llm_out) = (ms(plan.first_line), Outcome::Plan(first_target(&plan.text)));
                let (tr, tp, tg) = (ms(t_route), ms(t_pick), ms(t_greedy));
                let results = [
                    (llm_out, t_llm, 1),
                    if route_one { (Outcome::Click(jev_pick), tr + tp, 0) } else { (llm_out, tr + t_llm, 1) },
                    match greedy_pick { Some(n) => (Outcome::Click(n), tg, 0), None => (llm_out, tg + t_llm, 1) },
                    match greedy_pick { Some(n) => (Outcome::Click(n), tg, 1), None => (llm_out, tg.max(t_llm), 1) },
                ];
                for (ai, (out, t, calls)) in results.into_iter().enumerate() {
                    // A single-click request is right if the first action hits the right element.
                    // A multi-step one is right only if it went to the planner and its first step is right.
                    let ok = match out {
                        Outcome::Click(n) => single && want.contains(&n),
                        Outcome::Plan(n) => n.is_some_and(|n| want.contains(&n)),
                    };
                    let r = &mut rows[ai][li];
                    r.0 += ok as u32;
                    r.1 += 1;
                    r.2.push(t);
                    r.3 += calls;
                    let k = &mut by_kind[ai][li][(!single) as usize];
                    k.0 += ok as u32;
                    k.1 += 1;
                }
                if rep == 0 {
                    log.push_str(&format!(
                        "{}\t{req}\twant {want:?}\troute {}\tpick {jev_pick}\tgreedy {greedy_pick:?}\t{} -> {:?}\n",
                        c["screen"].as_str().unwrap(), route["route"]["choice"], l.label(), plan.text.lines().next().unwrap_or("")
                    ));
                }
            }
            eprint!(".");
        }
    }
    eprintln!();
    std::fs::create_dir_all("results")?;
    std::fs::write("results/routing-log.tsv", log)?;

    println!("\n| approach | LLM | first action right | single-click requests | multi-step requests | latency p50 / p95 | LLM calls |");
    println!("|---|---|---|---|---|---|---|");
    for (ai, name) in names.iter().enumerate() {
        for (li, l) in llms.iter().enumerate() {
            let (ok, n, lat, calls) = &rows[ai][li];
            let [s, m] = by_kind[ai][li];
            println!(
                "| {name} | `{}` | **{:.0}%** | {}/{} | {}/{} | {:.0} / {:.0} ms | {:.0}% |",
                l.label(), 100.0 * *ok as f64 / *n as f64, s.0, s.1, m.0, m.1, pct(lat, 0.5), pct(lat, 0.95), 100.0 * *calls as f64 / *n as f64
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_first_target() {
        assert_eq!(super::first_target("type #14 \"paraglide\"\npress Enter"), Some(14));
        assert_eq!(super::first_target("press ctrl+l\nclick #4"), Some(4));
        assert_eq!(super::first_target("done"), None);
    }
}

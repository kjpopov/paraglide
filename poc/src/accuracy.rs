//! Question 2: which fast model clicks accurately?
//! For each item: screenshot (long edge 1280, JPEG) + instruction → "click X Y" → inside the target box?

use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;

use crate::llm::{Client, Coords, Spec};

const MAX_EDGE: u32 = 1280;

#[derive(Deserialize)]
struct Item {
    image: String,
    instruction: String,
    bbox: [f64; 4], // x, y, w, h in original image pixels
    kind: String,
}

fn system_prompt(coords: Coords, w: u32, h: u32) -> String {
    let space = match coords {
        Coords::Pixels => format!("pixel coordinates in the {w}x{h} screenshot, origin top-left"),
        Coords::Norm1000 => "coordinates on a 0-1000 grid, where 0 0 is the top-left corner and 1000 1000 the bottom-right".into(),
    };
    format!(
        "You operate a computer. Find the user interface element the user describes in the screenshot. \
         Reply with exactly one line: click X Y, where X Y is the center of that element in {space}. No other text."
    )
}

/// First two numbers after "click", else the first two numbers anywhere.
pub fn parse_point(text: &str) -> Option<(f64, f64)> {
    let lower = text.to_lowercase();
    let tail = lower.find("click").map_or(lower.as_str(), |i| &lower[i..]);
    let nums: Vec<f64> = tail
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .filter_map(|s| s.trim_matches('.').parse().ok())
        .take(2)
        .collect();
    (nums.len() == 2).then(|| (nums[0], nums[1]))
}

pub async fn run(args: &[String]) -> Result<()> {
    let limit: usize = std::env::var("POC_LIMIT").ok().and_then(|s| s.parse().ok()).unwrap_or(usize::MAX);
    let specs: Vec<Spec> = args.iter().map(|s| Spec::parse(s)).collect::<Result<_>>()?;
    anyhow::ensure!(!specs.is_empty(), "usage: accuracy vendor:model[@pixels|@norm1000] ...");
    let data = Path::new("data");
    let items: Vec<Item> = serde_json::from_slice(&std::fs::read(data.join("accuracy.json")).context(
        "run: python3 -I scripts/fetch_screenspot.py 50",
    )?)?;
    let items = &items[..items.len().min(limit)];

    // Prepare every image once: downscale and JPEG, as the real agent would.
    let mut prepared = Vec::new();
    for it in items {
        let img = image::open(data.join(&it.image))?;
        let (ow, oh) = (img.width(), img.height());
        let s = (MAX_EDGE as f64 / ow.max(oh) as f64).min(1.0);
        let (w, h) = ((ow as f64 * s).round() as u32, (oh as f64 * s).round() as u32);
        let small = img.resize_exact(w, h, image::imageops::FilterType::Triangle).to_rgb8();
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&small)?;
        prepared.push((jpeg, w, h, s));
    }

    let client = Client::new()?;
    std::fs::create_dir_all("results")?;
    let mut summary = Vec::new();
    for spec in &specs {
        let file = format!("results/accuracy-{}-{:?}.jsonl", spec.label().replace(['/', ':'], "_"), spec.coords);
        let mut out = std::fs::File::create(&file)?;
        let (mut hits, mut errors, mut lat, mut dists, mut tin, mut tout) = (0, 0, vec![], vec![], 0u64, 0u64);
        let mut by_kind = std::collections::BTreeMap::<String, (u32, u32)>::new();
        for (it, (jpeg, w, h, s)) in items.iter().zip(&prepared) {
            let reply = if spec.vendor == "jev" {
                // Jev answers with a box in fractions of the image; click its centre.
                client.jev_box(&spec.model, &it.instruction, jpeg).await.map(|((fx, fy), conf, latency)| crate::llm::Reply {
                    text: format!("click {:.0} {:.0} (box confidence {conf:?})", fx * 1000.0, fy * 1000.0),
                    latency,
                    tokens_in: 0,
                    tokens_out: 0,
                })
            } else {
                client.chat(spec, &system_prompt(spec.coords, *w, *h), &it.instruction, Some(jpeg)).await
            };
            let (text, point, ms) = match reply {
                Ok(r) => {
                    lat.push(r.latency.as_secs_f64() * 1000.0);
                    tin += r.tokens_in;
                    tout += r.tokens_out;
                    let p = parse_point(&r.text).map(|(x, y)| match spec.coords {
                        Coords::Pixels => (x / s, y / s),
                        Coords::Norm1000 => (x / 1000.0 * (*w as f64) / s, y / 1000.0 * (*h as f64) / s),
                    });
                    (r.text, p, r.latency.as_millis())
                }
                Err(e) => {
                    errors += 1;
                    (format!("ERROR {e:#}"), None, 0)
                }
            };
            let [bx, by, bw, bh] = it.bbox;
            let hit = point.is_some_and(|(x, y)| x >= bx && x <= bx + bw && y >= by && y <= by + bh);
            if let Some((x, y)) = point {
                dists.push(((x - (bx + bw / 2.0)).powi(2) + (y - (by + bh / 2.0)).powi(2)).sqrt());
            }
            hits += hit as u32;
            let k = by_kind.entry(it.kind.clone()).or_default();
            k.0 += hit as u32;
            k.1 += 1;
            writeln!(out, "{}", json!({"image": it.image, "instruction": it.instruction, "reply": text, "point": point, "bbox": it.bbox, "hit": hit, "ms": ms}))?;
            print!("{}", if hit { '.' } else { 'x' });
            std::io::stdout().flush()?;
        }
        println!("  {}", spec.label());
        let pct = |v: &mut Vec<f64>, p: f64| {
            v.sort_by(f64::total_cmp);
            v.get(((v.len() as f64 - 1.0) * p).round() as usize).copied().unwrap_or(f64::NAN)
        };
        let n = items.len() as f64;
        let kinds = by_kind.iter().map(|(k, (h, t))| format!("{k} {h}/{t}")).collect::<Vec<_>>().join(", ");
        summary.push(format!(
            "| `{}` | {:?} | **{:.0}%** ({}) | {:.0} px | {:.0} / {:.0} ms | {:.0} / {:.0} | {} |",
            spec.label(),
            spec.coords,
            hits as f64 / n * 100.0,
            kinds,
            pct(&mut dists, 0.5),
            pct(&mut lat, 0.5),
            pct(&mut lat, 0.95),
            tin as f64 / n,
            tout as f64 / n,
            errors
        ));
    }
    println!("\n| model | coords | hit rate | median miss distance | latency p50 / p95 | tokens in / out per click | errors |");
    println!("|---|---|---|---|---|---|---|");
    for row in summary {
        println!("{row}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_point;

    #[test]
    fn parses_replies() {
        assert_eq!(parse_point("click 120 45"), Some((120.0, 45.0)));
        assert_eq!(parse_point("Click (120, 45)."), Some((120.0, 45.0)));
        assert_eq!(parse_point("```\nclick 12.5 7\n```"), Some((12.5, 7.0)));
        assert_eq!(parse_point("[512, 300]"), Some((512.0, 300.0)));
        assert_eq!(parse_point("I can't see it"), None);
    }
}

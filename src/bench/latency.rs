//! Question 3: where does the time go from end of speech to the first action?
//! Replays the recorded commands (bench/voice) through: VAD endpoint → STT → planner first line → input.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use silero_vad_crs::SileroVad;

use crate::llm::{Client, Spec};

use crate::voice::stt::{wav_bytes, Local, RATE};
use crate::{ms, pct};
const CHUNK: usize = 512; // Silero's 32 ms window at 16 kHz
/// Measured in question 1: portal pointer call (0.4 ms) + move to visible on screen (5.1 ms).
const INPUT_MS: f64 = 5.5;

struct Clip {
    name: String,
    truth: String,
    audio: Vec<f32>,
    /// End of speech in the audio, seconds (energy-based ground truth).
    speech_end: f64,
}

fn load_clips() -> Result<Vec<Clip>> {
    let dir = Path::new("bench/voice");
    let tsv = std::fs::read_to_string(dir.join("transcripts.tsv")).context("run scripts/record_commands.sh first")?;
    let mut clips = Vec::new();
    for line in tsv.lines() {
        let Some((file, truth)) = line.split_once('\t') else { continue };
        let Ok(r) = hound::WavReader::open(dir.join(file)) else { continue };
        let raw: Vec<f32> = r.into_samples::<i16>().filter_map(|s| s.ok()).map(|s| s as f32 / 32768.0).collect();
        // A Bluetooth mic sends exact zeros while it wakes up. An always-open mic (the Phase 2
        // design) is already awake, so start 100 ms before the first real sample.
        let Some(first) = raw.iter().position(|s| *s != 0.0) else {
            eprintln!("skip {file}: silent");
            continue;
        };
        let mut audio = raw[first.saturating_sub(RATE / 10)..].to_vec();
        // 20 ms frames: speech ends at the last frame within 20 dB of the loudest one.
        let rms: Vec<f32> = audio.chunks(RATE / 50).map(|f| (f.iter().map(|s| s * s).sum::<f32>() / f.len() as f32).sqrt()).collect();
        let peak = rms.iter().cloned().fold(0.0, f32::max);
        let last = rms.iter().rposition(|r| *r > peak * 0.1).unwrap_or(0);
        let speech_end = (last + 1) as f64 * 0.02;
        // Recordings stop right after the last word, so add 1.5 s of quiet room noise (-66 dBFS).
        let mut seed: u32 = 1;
        for _ in 0..RATE * 3 / 2 {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            audio.push(((seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5) * 0.001);
        }
        clips.push(Clip { name: file.into(), truth: truth.into(), audio, speech_end });
    }
    anyhow::ensure!(!clips.is_empty(), "no usable recordings in bench/voice");
    Ok(clips)
}

/// Stream the clip through Silero in 32 ms chunks; the endpoint fires after `silence_ms` of non-speech.
/// Returns (endpoint seconds into the audio, mean compute per chunk).
fn endpoint(clip: &Clip, silence_ms: f64) -> Result<(Option<f64>, Duration)> {
    let mut vad = SileroVad::new().map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let (mut started, mut quiet, mut compute) = (false, 0.0, Duration::ZERO);
    for (k, chunk) in clip.audio.chunks_exact(CHUNK).enumerate() {
        let t = Instant::now();
        let p = vad.forward_chunk(chunk).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        compute += t.elapsed();
        let now = (k + 1) as f64 * CHUNK as f64 / RATE as f64;
        if p > 0.5 {
            started = true;
            quiet = 0.0;
        } else if started && p < 0.35 {
            quiet += CHUNK as f64 / RATE as f64 * 1000.0;
            if quiet >= silence_ms {
                return Ok((Some(now), compute / (k as u32 + 1)));
            }
        }
    }
    Ok((None, compute / (clip.audio.len() / CHUNK).max(1) as u32))
}

/// Split one long take into bench/voice/cmdNN.wav: speech runs found by Silero, joined across pauses
/// shorter than 800 ms. Each clip keeps 300 ms before the speech and up to 1.5 s of real room
/// audio after it. The number of runs must match bench/voice/transcripts.tsv.
pub fn split(args: &[String]) -> Result<()> {
    let path = args.first().map(String::as_str).unwrap_or("bench/voice/take.wav");
    let audio: Vec<i16> = hound::WavReader::open(path)?.into_samples::<i16>().collect::<Result<_, _>>()?;
    let mut vad = SileroVad::new().map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let mut runs: Vec<(usize, usize)> = Vec::new(); // sample ranges of speech
    for (k, chunk) in audio.chunks_exact(CHUNK).enumerate() {
        let f: Vec<f32> = chunk.iter().map(|s| *s as f32 / 32768.0).collect();
        if vad.forward_chunk(&f).map_err(|e| anyhow::anyhow!("{e:?}"))? <= 0.5 {
            continue;
        }
        let (a, b) = (k * CHUNK, (k + 1) * CHUNK);
        match runs.last_mut() {
            Some(r) if a - r.1 < RATE * 8 / 10 => r.1 = b,
            _ => runs.push((a, b)),
        }
    }
    runs.retain(|(a, b)| b - a >= RATE / 5); // drop clicks and breaths under 200 ms
    let tsv = std::fs::read_to_string("bench/voice/transcripts.tsv")?;
    let names: Vec<&str> = tsv.lines().filter_map(|l| l.split('\t').next()).collect();
    for (i, (a, b)) in runs.iter().enumerate() {
        println!("  speech {:>2}: {:6.2}-{:6.2} s", i + 1, *a as f64 / RATE as f64, *b as f64 / RATE as f64);
    }
    anyhow::ensure!(
        runs.len() == names.len(),
        "found {} spoken commands, expected {}. Check the take (bench/voice/take.wav) and record again",
        runs.len(),
        names.len()
    );
    let spec = hound::WavSpec { channels: 1, sample_rate: RATE as u32, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    for (i, ((a, b), name)) in runs.iter().zip(&names).enumerate() {
        let next = runs.get(i + 1).map_or(audio.len(), |r| r.0);
        let (from, to) = (a.saturating_sub(RATE * 3 / 10), (b + RATE * 3 / 2).min(next.saturating_sub(RATE / 10)).max(*b));
        let mut w = hound::WavWriter::create(Path::new("bench/voice").join(name), spec)?;
        audio[from..to].iter().try_for_each(|s| w.write_sample(*s))?;
        w.finalize()?;
    }
    println!("Wrote {} clips to bench/voice/. Next: cargo run --release -- latency", names.len());
    Ok(())
}

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .replace("github.com", "github dot com")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

/// Word error rate: word-level edit distance / reference length.
fn wer(truth: &str, heard: &str) -> f64 {
    let (r, h) = (words(truth), words(heard));
    let mut d: Vec<usize> = (0..=h.len()).collect();
    for i in 1..=r.len() {
        let mut prev = d[0];
        d[0] = i;
        for j in 1..=h.len() {
            let cur = d[j];
            d[j] = (prev + (r[i - 1] != h[j - 1]) as usize).min(d[j] + 1).min(d[j - 1] + 1);
            prev = cur;
        }
    }
    d[h.len()] as f64 / r.len().max(1) as f64
}

/// `stt-bench [model]`: replays the requests saved in the session logs through Whisper settings and
/// compares each transcript with the full 30 s window's (the reference).
pub fn stt_bench(args: &[String]) -> Result<()> {
    let model = args.first().map_or("small", String::as_str);
    let mut clips = Vec::new();
    let logs = crate::platform::state_dir().join("logs");
    for dir in std::fs::read_dir(&logs)?.flatten() {
        for f in std::fs::read_dir(dir.path())?.flatten() {
            let path = f.path();
            if path.extension().is_some_and(|e| e == "wav") {
                let mut r = hound::WavReader::open(&path)?;
                let audio: Vec<f32> = r.samples::<i16>().map(|s| s.map(|v| v as f32 / 32768.0)).collect::<Result<_, _>>()?;
                clips.push(audio);
            }
        }
    }
    println!("{} recordings, model {model}", clips.len());
    let mut variants: Vec<(&str, Local)> = Vec::new();
    // Also measured on 136 requests (small, Vulkan): shrinking Whisper's 30 s window to the clip
    // (audio_ctx) is 3x faster but changes ~30% of words, so it is not used.
    for (name, flash) in [("standard attention", false), ("flash attention", true)] {
        let l = Local::load_with(model, flash)?;
        l.transcribe(&vec![0.0; RATE])?; // warm up
        variants.push((name, l));
    }
    let reference: Vec<String> = clips.iter().map(|a| variants[0].1.transcribe(a).map(|r| r.0)).collect::<Result<_>>()?;
    for (name, l) in &variants {
        let (mut times, mut same, mut words, mut wrong) = (Vec::new(), 0, 0, 0);
        for (a, want) in clips.iter().zip(&reference) {
            let (got, dt) = l.transcribe(a)?;
            times.push(dt.as_millis());
            let (g, w) = (crate::agent::memory::words(&got), crate::agent::memory::words(want));
            same += (g == w) as usize;
            if g != w && *name != variants[0].0 {
                println!("  full:  {want}\n  {name}: {got}");
            }
            words += w.len();
            wrong += w.iter().filter(|x| !g.contains(x)).count() + g.len().saturating_sub(w.len());
        }
        times.sort();
        println!("{name:28} p50 {:4} ms  p90 {:4} ms   same text {same}/{}   words off {:.1}%",
                 times[times.len() / 2], times[times.len() * 9 / 10], clips.len(), 100.0 * wrong as f64 / words.max(1) as f64);
    }
    Ok(())
}

const PLANNER: &str = "You operate a computer for the user by writing command lines, one per line, no other text. \
Commands: click X Y \"label\" | type \"text\" | press KEY[+KEY] | scroll X Y DX DY | open \"App or URL\" | done \"summary\". \
Coordinates are pixels in the attached screenshot. Write only the next few commands, then stop.";

pub async fn run(args: &[String]) -> Result<()> {
    let opt = |name: &str, default: &str| -> String {
        args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| default.into())
    };
    let stts: Vec<String> = opt("--stt", "groq:whisper-large-v3-turbo,local:base,local:small").split(',').map(String::from).collect();
    let planners: Vec<Spec> = opt("--planner", "groq:qwen/qwen3.8-27b").split(',').map(Spec::parse).collect::<Result<_>>()?;
    let endpoint_ms: f64 = opt("--endpoint", "300").parse()?;
    let clips = load_clips()?;
    println!("{} clips: {}", clips.len(), clips.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(" "));

    // 1. End of speech: how long after the last word each silence threshold fires, and whether it cut anyone off.
    println!("\n### End of speech (Silero VAD, 32 ms chunks)\n");
    println!("| silence threshold | fires after last word p50 / p95 | cut off mid-request | missed | VAD compute per chunk |");
    println!("|---|---|---|---|---|");
    let mut cut_at = Vec::new();
    for thr in [200.0, 300.0, 500.0, 800.0] {
        let (mut delays, mut early, mut missed, mut comp) = (vec![], 0, 0, vec![]);
        for c in &clips {
            let (end, per_chunk) = endpoint(c, thr)?;
            comp.push(per_chunk.as_secs_f64() * 1e6);
            match end {
                Some(t) if t < c.speech_end - 0.05 => early += 1,
                Some(t) => delays.push((t - c.speech_end) * 1000.0),
                None => missed += 1,
            }
            if thr == endpoint_ms {
                cut_at.push(end.unwrap_or(c.audio.len() as f64 / RATE as f64));
            }
        }
        println!(
            "| {thr:.0} ms | {:.0} / {:.0} ms | {early}/{} | {missed} | {:.0} µs |",
            pct(&delays, 0.5),
            pct(&delays, 0.95),
            clips.len(),
            pct(&comp, 0.5)
        );
    }
    let endpoint_delay: Vec<f64> = clips.iter().zip(&cut_at).map(|(c, t)| ((t - c.speech_end) * 1000.0).max(0.0)).collect();

    // 2. Speech to text on the audio up to the endpoint, as the real agent would send it.
    println!("\n### Speech to text (audio up to the {endpoint_ms:.0} ms endpoint)\n");
    println!("| STT | connection | latency p50 / p95 | word error rate | model load |");
    println!("|---|---|---|---|---|");
    let segment = |i: usize| &clips[i].audio[..((cut_at[i] * RATE as f64) as usize).min(clips[i].audio.len())];
    let mut stt_lat: Vec<(String, Vec<f64>)> = Vec::new();
    let mut heard_log = String::new();
    for stt in &stts {
        let (vendor, model) = stt.split_once(':').context("--stt vendor:model")?;
        if vendor == "local" {
            let (local, load) = Local::load(model)?;
            local.transcribe(segment(0))?; // warm-up, not counted
            let (mut lat, mut errs) = (vec![], vec![]);
            for (i, c) in clips.iter().enumerate() {
                let (text, d) = local.transcribe(segment(i))?;
                lat.push(ms(d));
                errs.push(wer(&c.truth, &text));
                heard_log += &format!("{stt}\t{}\t{text}\n", c.name);
            }
            println!("| `{stt}` ({}) | in-process | {:.0} / {:.0} ms | {:.0}% | {:.1} s |", if cfg!(feature = "gpu") { "GPU, Vulkan" } else { "CPU, 6 threads" }, pct(&lat, 0.5), pct(&lat, 0.95), errs.iter().sum::<f64>() / errs.len() as f64 * 100.0, load.as_secs_f64());
            stt_lat.push((stt.clone(), lat));
        } else {
            for warm in [false, true] {
                let shared = Client::new()?;
                if warm {
                    shared.transcribe(vendor, model, wav_bytes(segment(0))?).await?; // open the connection
                }
                let (mut lat, mut errs) = (vec![], vec![]);
                for (i, c) in clips.iter().enumerate() {
                    let fresh;
                    let client = if warm { &shared } else { fresh = Client::new()?; &fresh };
                    let (text, d) = client.transcribe(vendor, model, wav_bytes(segment(i))?).await?;
                    lat.push(ms(d));
                    errs.push(wer(&c.truth, &text));
                    if warm {
                        heard_log += &format!("{stt}\t{}\t{text}\n", c.name);
                    }
                }
                let label = if warm { "warm (kept open)" } else { "cold (new each time)" };
                println!("| `{stt}` | {label} | {:.0} / {:.0} ms | {:.0}% | - |", pct(&lat, 0.5), pct(&lat, 0.95), errs.iter().sum::<f64>() / errs.len() as f64 * 100.0);
                stt_lat.push((format!("{stt} {}", if warm { "warm" } else { "cold" }), lat));
            }
        }
    }
    std::fs::create_dir_all("results")?;
    std::fs::write("bench/results/latency-transcripts.tsv", &heard_log)?;

    // 3. Planner: time to the first complete command line, streamed, warm connection, fixed screenshot.
    println!("\n### Planner (streamed, warm connection, ScreenSpot screenshot + the true request)\n");
    println!("| planner | first token p50 / p95 | first command line p50 / p95 |");
    println!("|---|---|---|");
    let img = image::open("data/screenspot/".to_string() + &first_image()?)?;
    let s = (1280.0 / img.width().max(img.height()) as f64).min(1.0);
    let small = img.resize_exact((img.width() as f64 * s) as u32, (img.height() as f64 * s) as u32, image::imageops::FilterType::Triangle).to_rgb8();
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&small)?;
    let client = Client::new()?;
    let mut plan_lat: Vec<(String, Vec<f64>)> = Vec::new();
    for spec in &planners {
        client.chat_stream(spec, PLANNER, "scroll down", Some(&jpeg), None).await?; // warm-up
        let (mut ft, mut fl) = (vec![], vec![]);
        for c in &clips {
            let r = client.chat_stream(spec, PLANNER, &c.truth, Some(&jpeg), None).await?;
            ft.push(ms(r.first_token));
            fl.push(ms(r.first_line));
        }
        println!("| `{}` | {:.0} / {:.0} ms | {:.0} / {:.0} ms |", spec.label(), pct(&ft, 0.5), pct(&ft, 0.95), pct(&fl, 0.5), pct(&fl, 0.95));
        plan_lat.push((spec.label(), fl));
    }

    // 4. Waterfall: per clip, end of speech → endpoint → text → first command → input visible.
    println!("\n### End of speech → first action visible (p50 / p95 of per-clip totals)\n");
    println!("| STT | planner | endpoint | STT | planner first line | input | **total** |");
    println!("|---|---|---|---|---|---|---|");
    for (stt, sl) in &stt_lat {
        for (pl, fl) in &plan_lat {
            let totals: Vec<f64> = (0..clips.len()).map(|i| endpoint_delay[i] + sl[i] + fl[i] + INPUT_MS).collect();
            println!(
                "| `{stt}` | `{pl}` | {:.0} ms | {:.0} ms | {:.0} ms | {INPUT_MS} ms | **{:.0} / {:.0} ms** |",
                pct(&endpoint_delay, 0.5),
                pct(sl, 0.5),
                pct(fl, 0.5),
                pct(&totals, 0.5),
                pct(&totals, 0.95)
            );
        }
    }
    Ok(())
}

fn first_image() -> Result<String> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read("data/accuracy.json")?)?;
    Ok(v[0]["image"].as_str().context("accuracy.json")?.trim_start_matches("screenspot/").to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn wer_counts_word_edits() {
        assert_eq!(super::wer("open firefox", "Open Firefox."), 0.0);
        assert_eq!(super::wer("go to github dot com", "go to github.com"), 0.0);
        assert_eq!(super::wer("scroll down", "scroll town"), 0.5);
        assert_eq!(super::wer("press enter", ""), 1.0);
    }
}

//! Understanding what you said: one fast text-only model call turns the transcript into commands,
//! `look "goal"` (needs the screen), `wait` (you stopped mid-sentence) or `ignore` (not a request).
//! It replaces the hand-written phrasing rules, which broke on "search on google for deepseek".

use crate::pct;
use crate::llm::{Client, Spec};
use crate::run::{parse_line, Cmd};
use anyhow::{Context, Result};
use serde_json::Value;
use std::time::Instant;

pub const SYSTEM: &str = "\
You turn what someone just said to their computer into actions. Reply with lines only, nothing else.\n\
\n\
Commands, one per line:\n\
search \"words\"       a web search shown in the browser (best for questions and anything recent)\n\
open \"url or app\"    a website (a full URL) or an app by its name\n\
press KEYS           e.g. ctrl+t new tab, ctrl+w close tab, alt+left back, f5 reload, enter, home;\n\
                     media keys: volumeup, volumedown, mute, playpause, nexttrack, prevtrack\n\
type \"text\"          type into whatever is focused\n\
scroll down N | scroll up N   (N mouse-wheel steps, 1-10; \"a bit\" is 3)\n\
look \"goal\"          anything that needs to see the screen: clicking, reading, choosing, filling in,\n\
                     several steps inside a page or app. The goal restates the request clearly.\n\
show \"goal\"          they ask how to do something or where something is (\"how do I...\", \"where is...\",\n\
                     \"show me how to...\"): you point at it on screen and explain, and do nothing yourself.\n\
\n\
Or one word alone:\n\
wait      they stopped mid-sentence (\"search for...\", \"I want you to\", \"and go to...\")\n\
ignore    not a request: filler, thanks, talking to someone else\n\
good      they say the last result was right (\"perfect\", \"that worked\")\n\
bad       they say the last result was wrong (\"no, that's wrong\", \"not that\")\n\
stop      they want you to stop what you're doing for them, nothing else (\"stop\", \"cancel\",\n\
          \"never mind\"); shutting down or closing things is a command, not stop\n\
\n\
Rules:\n\
- Do what you can without seeing the screen first, then look if more is needed. Two lines:\n\
  open \"https://www.youtube.com\"\n\
  look \"play some lo-fi music\"\n\
- If they want an answer, a result or a comparison, search and then look to read it and report back.\n\
- A search holds only what to search for: \"search on google for deepseek\" -> search \"deepseek\".\n\
- Websites get their real URL: \"artificial analysis\" -> open \"https://artificialanalysis.ai\".\n\
- Searches and URLs open in the browser by themselves: don't open the browser first.\n\
- Their words come from speech-to-text, which mishears names: read them by how they sound (\"your code\", \"VS Gold\",\n\
  \"vscore\" -> VS Code). A name you can't place goes into the look goal as heard, marked as possibly misheard, so the\n\
  screen can settle it: \"click on spot a fly\" -> look \"click the item whose name sounds like 'spot a fly' (may be misheard)\"\n\
- Use their recent requests for what this one leaves out, and write those details into look goals in\n\
  full: after flights to Delhi, \"book on Chrome\" -> open \"chrome\" / look \"book a flight to Delhi on Skyscanner\".\n\
- Searching inside a site (the one they're on, or one they name): open the site's search URL when\n\
  you know it, no need to look: \"search lofi beats\" on YouTube ->\n\
  open \"https://www.youtube.com/results?search_query=lofi+beats\"\n\
- End a line with RISKY if it sends, posts, buys, deletes, closes unsaved work, shuts down or runs\n\
  terminal commands.\n\
- If they correct or replace their previous request (\"no wait, Brave\", \"actually make it Chrome\"),\n\
  start with the line: instead\n\
  then the commands for the corrected request in full.\n\
- Volume and media: use the media keys (\"volume down\" -> press volumedown, \"pause it\" -> press playpause).\n\
- Speech-to-text mishears: answer what they meant.";

/// What the model made of an utterance.
#[derive(Debug, Default)]
pub struct Understood {
    pub wait: bool,
    pub ignore: bool,
    /// "good" / "bad": a verdict on the previous request, as a reward.
    pub feedback: Option<f32>,
    /// Commands in order, with their RISKY flag. A `Look` hands the rest to the screenshot agent.
    pub cmds: Vec<(Cmd, bool)>,
    /// "stop": end what is running, do nothing else.
    pub stop: bool,
    /// A correction of the previous request: it replaces what is running.
    pub instead: bool,
    /// The model's reply, for the log.
    pub raw: String,
}

pub fn parse(reply: &str) -> Understood {
    let mut u = Understood::default();
    for line in reply.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match line.to_lowercase().trim_end_matches('.') {
            "wait" => u.wait = true,
            "ignore" => u.ignore = true,
            "good" => u.feedback = Some(1.0),
            "bad" => u.feedback = Some(-1.0),
            "stop" => u.stop = true,
            "instead" => u.instead = true,
            _ => u.cmds.extend(parse_line(line)),
        }
    }
    u
}

/// Default: 40/40 on bench/understand.json with the fastest first line (728 ms p50).
pub const MODEL: &str = "openrouter:qwen/qwen3.8-27b+cerebras";
/// Also 40/40, slower; used when the first one fails.
pub const FALLBACK: &str = "openrouter:google/gemini-3.5-flash-lite";

/// Understand one utterance. Owned arguments so it can run in the background while you talk.
pub async fn understand(client: Client, said: String, browser: String, previous: Option<String>) -> Result<Understood> {
    let user = user_prompt(&said, &browser, previous.as_deref());
    let mut last_err = None;
    for m in [MODEL, FALLBACK] {
        match client.chat_stream(&Spec::parse(m)?, SYSTEM, &user, None, None).await {
            Ok(s) => return Ok(Understood { raw: s.text.trim().to_string(), ..parse(&s.text) }),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap())
}

/// The language they speak (PARAGLIDE_LANGUAGE): an ISO 639-1 code, "auto", or "en" when unset.
pub fn language() -> String {
    std::env::var("PARAGLIDE_LANGUAGE").ok().map(|l| l.trim().to_lowercase()).filter(|l| !l.is_empty()).unwrap_or_else(|| "en".into())
}

pub fn user_prompt(said: &str, browser: &str, previous: Option<&str>) -> String {
    let prev = previous.map_or(String::new(), |p| format!("Their recent requests, oldest first, and what came of them:\n{p}\n"));
    let lang = match language().as_str() {
        "en" => String::new(),
        l => format!("They may speak in another language ({l}): write commands and look goals in English, and text to type in their words.\n"),
    };
    format!("The browser is {browser}.\n{lang}{prev}They said: {said}")
}

/// `understand-bench [--models a,b]`: score models on bench/understand.json (accuracy and time to first line).
pub async fn bench(args: &[String]) -> Result<()> {
    let models: Vec<String> = args
        .iter()
        .position(|a| a == "--models")
        .and_then(|i| args.get(i + 1))
        .map_or("openrouter:deepseek/deepseek-v4.1-flash-1214,openrouter:google/gemini-3.5-flash-lite".into(), String::clone)
        .split(',')
        .map(str::to_string)
        .collect();
    let cases: Vec<Value> = serde_json::from_str(&std::fs::read_to_string("bench/understand.json")?)?;
    let client = Client::new()?;
    for m in &models {
        let spec = Spec::parse(m)?;
        let (mut right, mut firsts) = (0, Vec::new());
        let t_all = Instant::now();
        for c in &cases {
            let said = c["said"].as_str().context("said")?;
            let user = user_prompt(said, "Brave", c["context"].as_str());
            let s = match client.chat_stream(&spec, SYSTEM, &user, None, None).await {
                Ok(s) => s,
                Err(e) => {
                    println!("  {said:?}: error {e:#}");
                    continue;
                }
            };
            firsts.push(s.first_line.as_secs_f64() * 1000.0);
            if check(&parse(&s.text), &c["want"]) {
                right += 1;
            } else {
                println!("  miss {said:?} -> {}", s.text.trim().replace('\n', " / "));
            }
        }
        println!(
            "{m}: {right}/{} right · first line p50 {:.0} ms p90 {:.0} ms · {:.0} s total\n",
            cases.len(),
            pct(&firsts, 0.5),
            pct(&firsts, 0.9),
            t_all.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

fn norm(s: &str) -> String {
    s.to_lowercase().replace(" dot ", ".").split(|c: char| !c.is_alphanumeric() && !"./+-".contains(c)).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

fn check(u: &Understood, want: &Value) -> bool {
    let kind = if u.stop {
        "stop"
    } else if u.wait {
        "wait"
    } else if u.ignore {
        "ignore"
    } else if u.cmds.iter().any(|(c, _)| matches!(c, Cmd::Look(_))) {
        "look"
    } else if u.cmds.iter().any(|(c, _)| matches!(c, Cmd::Show(_))) {
        "show"
    } else {
        "do"
    };
    let line = |c: &Cmd| match c {
        Cmd::Press(k) => format!("press {}", k.to_lowercase()),
        Cmd::Scroll(n) => format!("scroll {}", if *n > 0 { "down" } else { "up" }),
        Cmd::Look(_) => "look".into(),
        other => format!("{other:?}").to_lowercase(),
    };
    let cmds = || u.cmds.iter().map(|(c, _)| c);
    want.as_object().unwrap().iter().all(|(k, v)| {
        let s = v.as_str().unwrap_or_default();
        match k.as_str() {
            "kind" => kind == s,
            "kind_in" => v.as_array().unwrap().iter().any(|x| x == kind),
            "search" => cmds().any(|c| matches!(c, Cmd::Search(q) if norm(q) == norm(s))),
            "search_has" => cmds().any(|c| matches!(c, Cmd::Search(q) if norm(q).contains(&norm(s)))),
            "look_has" => cmds().any(|c| matches!(c, Cmd::Look(g) if norm(g).contains(&norm(s)))),
            "open_has" => cmds().any(|c| matches!(c, Cmd::Open(t) if norm(t).replace(' ', "").contains(&norm(s).replace(' ', "")))),
            "press" => cmds().any(|c| matches!(c, Cmd::Press(p) if p.to_lowercase() == s)),
            "type" => cmds().any(|c| matches!(c, Cmd::Type(t) if norm(t) == norm(s))),
            "scroll" => cmds().any(|c| matches!(c, Cmd::Scroll(n) if (*n > 0) == (s == "down"))),
            "any_of" => v.as_array().unwrap().iter().any(|o| cmds().any(|c| line(c) == o.as_str().unwrap_or_default())),
            "risky" => u.cmds.iter().any(|(_, r)| *r),
            "instead" => u.instead == v.as_bool().unwrap_or(true),
            _ => false,
        }
    })
}

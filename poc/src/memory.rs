//! Learning from experience. Every live request becomes an episode with a reward:
//! - finished with done: +1; interrupted by you: -0.5; kill switch, loops, limits, errors: -1
//! - rephrasing the same request within 15 s marks the previous one -1 (it didn't work)
//! - saying "that's wrong" / "good job" sets the previous one to -1 / +1
//!
//! The planner is shown what worked (and what failed) for similar requests: accuracy.
//! A request that worked twice with the same position-free steps is replayed without the
//! model: speed. Stored in ~/.local/state/paraglide/memory.jsonl (local, never in git); it is
//! also a ready dataset for fine-tuning later.
//! ponytail: word-overlap similarity, not embeddings; fine at thousands of episodes.

use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::portal::state_dir;

const REPHRASE_WINDOW_MS: u64 = 15_000;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Episode {
    pub id: u64, // unix ms when it ended
    pub request: String,
    pub route: String,
    pub how: String,
    pub steps: Vec<String>,
    pub turns: u32,
    pub total_ms: u64,
    pub reward: f32,
    pub session: String,
}

/// One line of memory.jsonl: an episode, or a later change to an episode's reward.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Line {
    Episode(Episode),
    Feedback { feedback_for: u64, reward: f32, why: String },
}

pub struct Memory {
    file: File,
    pub episodes: Vec<Episode>,
}

pub fn path() -> PathBuf {
    state_dir().join("memory.jsonl")
}

/// Lowercase words only: "Go to GitHub.com!" -> ["go", "to", "github", "com"].
pub fn words(s: &str) -> Vec<String> {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

/// Word overlap (Jaccard) between two requests, 0..1.
pub fn similarity(a: &str, b: &str) -> f32 {
    let (a, b): (std::collections::HashSet<_>, std::collections::HashSet<_>) = (words(a).into_iter().collect(), words(b).into_iter().collect());
    let union = a.union(&b).count();
    if union == 0 { 0.0 } else { a.intersection(&b).count() as f32 / union as f32 }
}

pub fn reward_for(how: &str) -> f32 {
    match how {
        "done" => 1.0,
        "interrupted" => -0.5,
        "no_commands" | "dry_run" => 0.0,
        _ => -1.0, // kill_switch, repeating, turn_limit, time_limit, error
    }
}

/// "that's wrong" -> Some(-1), "good job" -> Some(+1): feedback on the previous request, not a
/// command. Only short sentences count, so "search for good restaurants" stays a request.
pub fn feedback(said: &str) -> Option<f32> {
    let w = words(said);
    let s = format!(" {} ", w.join(" "));
    if w.len() > 5 {
        return None;
    }
    let bad = [" wrong ", " not that ", " didn t work ", " didnt work ", " doesn t work ", " bad ", " failed "];
    let good = [" good ", " perfect ", " correct ", " that s right ", " thats right ", " well done ", " nice ", " great ", " it worked ", " that worked "];
    if bad.iter().any(|b| s.contains(b)) {
        Some(-1.0)
    } else if good.iter().any(|g| s.contains(g)) && !s.contains(" not ") {
        Some(1.0)
    } else {
        None
    }
}

impl Memory {
    pub fn load() -> Result<Self> {
        let p = path();
        std::fs::create_dir_all(p.parent().unwrap())?;
        let mut episodes: Vec<Episode> = Vec::new();
        let mut index: HashMap<u64, usize> = HashMap::new();
        for line in std::fs::read_to_string(&p).unwrap_or_default().lines() {
            match serde_json::from_str::<Line>(line) {
                Ok(Line::Episode(e)) => {
                    index.insert(e.id, episodes.len());
                    episodes.push(e);
                }
                Ok(Line::Feedback { feedback_for, reward, .. }) => {
                    if let Some(&i) = index.get(&feedback_for) {
                        episodes[i].reward = reward;
                    }
                }
                Err(_) => {}
            }
        }
        let file = File::options().create(true).append(true).open(&p)?;
        Ok(Self { file, episodes })
    }

    fn write(&self, line: &Line) {
        if let Ok(s) = serde_json::to_string(line) {
            let _ = (&self.file).write_all(format!("{s}\n").as_bytes());
        }
    }

    pub fn record(&mut self, e: Episode) {
        self.write(&Line::Episode(e.clone()));
        self.episodes.push(e);
    }

    /// Change the reward of the last episode (explicit feedback or a rephrase). Returns its request.
    pub fn rescore_last(&mut self, reward: f32, why: &str) -> Option<String> {
        let last = self.episodes.last_mut()?;
        last.reward = reward;
        let (id, request) = (last.id, last.request.clone());
        self.write(&Line::Feedback { feedback_for: id, reward, why: why.into() });
        Some(request)
    }

    /// Lower an episode's reward (never raises it: a rephrase's -1 stays -1).
    pub fn rescore(&mut self, id: u64, reward: f32, why: &str) {
        if let Some(e) = self.episodes.iter_mut().find(|e| e.id == id) {
            if reward < e.reward {
                e.reward = reward;
                self.write(&Line::Feedback { feedback_for: id, reward, why: why.into() });
            }
        }
    }

    /// A new request that rephrases the previous one soon after it ended means that one failed.
    pub fn rephrase_of_last(&self, said: &str, now_ms: u64) -> bool {
        self.episodes.last().is_some_and(|e| {
            e.reward > 0.0 && now_ms.saturating_sub(e.id) < REPHRASE_WINDOW_MS && similarity(&e.request, said) >= 0.6
        })
    }

    /// Notes for the planner: steps that worked for similar requests, and what failed.
    pub fn hints(&self, said: &str) -> String {
        let mut scored: Vec<(f32, &Episode)> =
            self.episodes.iter().filter(|e| !e.steps.is_empty()).map(|e| (similarity(&e.request, said), e)).filter(|(s, _)| *s >= 0.5).collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.id.cmp(&a.1.id)));
        let fmt = |e: &Episode| e.steps.iter().map(|s| strip_coords(s)).collect::<Vec<_>>().join(" / ");
        let good: Vec<String> = scored.iter().filter(|(_, e)| e.reward > 0.0).take(3).map(|(_, e)| format!("- \"{}\": {}", e.request, fmt(e))).collect();
        let bad: Vec<String> = scored.iter().filter(|(_, e)| e.reward < 0.0).take(2).map(|(_, e)| format!("- \"{}\": {} ({})", e.request, fmt(e), e.how)).collect();
        let mut out = String::new();
        if !good.is_empty() {
            out += &format!("\nSteps that worked before for similar requests (positions may differ now):\n{}", good.join("\n"));
        }
        if !bad.is_empty() {
            out += &format!("\nSteps that did NOT work before, avoid repeating them:\n{}", bad.join("\n"));
        }
        out
    }

    /// Steps to replay without the model: the same request (same words) worked at least twice with
    /// identical steps that don't click by position, start by opening something, and never failed since.
    pub fn replay(&self, said: &str) -> Option<Vec<String>> {
        let key = words(said);
        let same: Vec<&Episode> = self.episodes.iter().filter(|e| words(&e.request) == key && !e.steps.is_empty()).collect();
        let last = same.last()?;
        if last.reward <= 0.0 {
            return None;
        }
        let wins = same.iter().rev().take_while(|e| e.reward > 0.0).filter(|e| e.steps == last.steps).count();
        let safe = last.steps.first().is_some_and(|s| s.to_lowercase().starts_with("open "))
            && last.steps.iter().all(|s| {
                let l = s.to_lowercase();
                !l.starts_with("click") && !l.ends_with("risky")
            });
        (wins >= 2 && safe).then(|| last.steps.clone())
    }
}

/// `click 120 45 "Search"` -> `click "Search"`: past positions are rarely right on today's screen.
pub fn strip_coords(step: &str) -> String {
    match step.split_once('"') {
        Some((head, rest)) if head.trim_start().to_lowercase().starts_with("click") => format!("click \"{rest}"),
        _ => step.to_string(),
    }
}

/// `stats`: is it getting better? Success rate and speed per session, and how often it replayed.
pub fn stats() -> Result<()> {
    let m = Memory::load()?;
    if m.episodes.is_empty() {
        println!("no episodes yet in {} (live runs record them)", path().display());
        return Ok(());
    }
    let mut sessions: Vec<String> = Vec::new();
    for e in &m.episodes {
        if !sessions.contains(&e.session) {
            sessions.push(e.session.clone());
        }
    }
    println!("| session | requests | success | median time | model turns per request | replayed (no model) |");
    println!("|---|---|---|---|---|---|");
    for s in &sessions {
        let es: Vec<&Episode> = m.episodes.iter().filter(|e| &e.session == s).collect();
        let n = es.len() as f32;
        let mut t: Vec<u64> = es.iter().map(|e| e.total_ms).collect();
        t.sort();
        println!(
            "| {s} | {} | {:.0}% | {} ms | {:.1} | {} |",
            es.len(),
            100.0 * es.iter().filter(|e| e.reward > 0.0).count() as f32 / n,
            t[t.len() / 2],
            es.iter().map(|e| e.turns as f32).sum::<f32>() / n,
            es.iter().filter(|e| e.route == "learned").count()
        );
    }
    println!("\nmemory: {} ({} episodes)", path().display(), m.episodes.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(id: u64, request: &str, steps: &[&str], reward: f32) -> Episode {
        Episode {
            id,
            request: request.into(),
            route: "agent".into(),
            how: if reward > 0.0 { "done".into() } else { "repeating".into() },
            steps: steps.iter().map(|s| s.to_string()).collect(),
            turns: 1,
            total_ms: 1000,
            reward,
            session: "s".into(),
        }
    }

    fn mem(episodes: Vec<Episode>) -> Memory {
        Memory { file: File::options().append(true).create(true).open(std::env::temp_dir().join("paraglide-memory-test.jsonl")).unwrap(), episodes }
    }

    #[test]
    fn replays_only_repeated_position_free_wins() {
        let steps = ["open \"Brave\"", "press ctrl+l", "type \"github.com\"", "press enter"];
        let m = mem(vec![ep(1, "go to github", &steps, 1.0), ep(2, "Go to GitHub.", &steps, 1.0)]);
        assert_eq!(m.replay("go to github"), Some(steps.iter().map(|s| s.to_string()).collect()));
        let m = mem(vec![ep(1, "go to github", &steps, 1.0)]);
        assert_eq!(m.replay("go to github"), None, "one win is not enough");
        let clicks = ["open \"Brave\"", "click 10 20 \"GitHub\""];
        let m = mem(vec![ep(1, "go to github", &clicks, 1.0), ep(2, "go to github", &clicks, 1.0)]);
        assert_eq!(m.replay("go to github"), None, "clicks by position are never replayed");
        let m = mem(vec![ep(1, "go to github", &steps, 1.0), ep(2, "go to github", &steps, 1.0), ep(3, "go to github", &steps, -1.0)]);
        assert_eq!(m.replay("go to github"), None, "a failure since blocks replay");
    }

    #[test]
    fn hints_and_feedback() {
        let m = mem(vec![ep(1, "open github in brave", &["click 1 2 \"GitHub\""], 1.0), ep(2, "open github in chrome", &["type \"x\""], -1.0)]);
        let h = m.hints("open github in brave please");
        assert!(h.contains("click \"GitHub\"") && !h.contains("1 2"), "{h}");
        assert!(h.contains("did NOT work"), "{h}");
        assert_eq!(feedback("That's wrong."), Some(-1.0));
        assert_eq!(feedback("Good job!"), Some(1.0));
        assert_eq!(feedback("open github"), None);
        assert_eq!(feedback("that is wrong"), Some(-1.0));
        assert_eq!(feedback("no, that didn't work"), Some(-1.0));
        assert_eq!(feedback("search for good restaurants near me"), None);
        assert!(similarity("search for cats", "search for cats please") >= 0.6);
    }
}

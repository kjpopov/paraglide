//! OpenAI-compatible chat client for any vendor, plus key lookup.
//! Keys come from the environment (or a gitignored .env loaded into it), or the GNOME keyring (secret-tool).

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Coords {
    Pixels,
    Norm1000,
}

#[derive(Clone, Debug)]
pub struct Spec {
    pub vendor: String,
    pub model: String,
    pub coords: Coords,
    /// OpenRouter only: pin the upstream provider (`openrouter:model+cerebras`), no fallback.
    pub route: Option<String>,
}

impl Spec {
    /// `vendor:model[+upstream][@pixels|@norm1000]`; Gemini defaults to its 0-1000 grid.
    pub fn parse(s: &str) -> Result<Self> {
        let (s, coords) = match s.rsplit_once('@') {
            Some((s, "pixels")) => (s, Some(Coords::Pixels)),
            Some((s, "norm1000")) => (s, Some(Coords::Norm1000)),
            _ => (s, None),
        };
        let (s, route) = match s.rsplit_once('+') {
            Some((s, r)) => (s, Some(r.to_string())),
            None => (s, None),
        };
        let (vendor, model) = s.split_once(':').context("model spec is vendor:model")?;
        anyhow::ensure!(route.is_none() || vendor == "openrouter", "+upstream works with openrouter: only");
        // Gemini models point on a 0-1000 grid, whoever serves them (Google or OpenRouter).
        let coords = coords.unwrap_or(if vendor == "gemini" || vendor == "jev" || model.contains("gemini") { Coords::Norm1000 } else { Coords::Pixels });
        base_url(vendor)?;
        Ok(Self { vendor: vendor.into(), model: model.into(), coords, route })
    }

    pub fn label(&self) -> String {
        match &self.route {
            Some(r) => format!("{}:{}+{r}", self.vendor, self.model),
            None => format!("{}:{}", self.vendor, self.model),
        }
    }
}

/// Models on your own machine (or server): no key needed unless the server wants one.
fn local(vendor: &str) -> bool {
    matches!(vendor, "ollama" | "lmstudio" | "local")
}

fn base_url(vendor: &str) -> Result<String> {
    let env = |var: &str, default: &str| std::env::var(var).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_string());
    Ok(match vendor {
        "ollama" => return Ok(env("OLLAMA_BASE_URL", "http://127.0.0.1:11434/v1")),
        "lmstudio" => return Ok(env("LMSTUDIO_BASE_URL", "http://127.0.0.1:1234/v1")),
        // vLLM, llama.cpp's server or any other OpenAI-compatible server.
        "local" => return std::env::var("PARAGLIDE_BASE_URL").context("local: set PARAGLIDE_BASE_URL (for example http://127.0.0.1:8000/v1)"),
        "anthropic" => "https://api.anthropic.com/v1",
        "groq" => "https://api.groq.com/openai/v1",
        "gemini" => "https://generativelanguage.googleapis.com/v1beta/openai",
        "openrouter" => "https://openrouter.ai/api/v1",
        "cerebras" => "https://api.cerebras.ai/v1",
        "openai" => "https://api.openai.com/v1",
        // TypeSafe Jev through OpenRouter's Decisions API (same OpenRouter key).
        "jev" => "https://openrouter.ai/api/v1",
        _ => bail!("unknown vendor {vendor} (openrouter, groq, cerebras, gemini, openai, anthropic, ollama, lmstudio, local)"),
    }
    .to_string())
}

/// Env var first (GROQ_API_KEY ...), then `secret-tool lookup service paraglide provider <vendor>`.
pub fn key(vendor: &str) -> Result<String> {
    let vendor = if vendor == "jev" { "openrouter" } else { vendor };
    // Just pasted into the settings panel: the newest thing you told us.
    if let Some(k) = pasted().lock().unwrap().iter().find(|(v, _)| v == vendor) {
        return Ok(k.1.clone());
    }
    let var = format!("{}_API_KEY", vendor.to_uppercase());
    if let Ok(k) = std::env::var(&var) {
        if !k.is_empty() {
            return Ok(k);
        }
    }
    if local(vendor) {
        return Ok("local".into());
    }
    let out = std::process::Command::new("secret-tool")
        .args(["lookup", "service", "paraglide", "provider", vendor])
        .output();
    match out {
        Ok(o) if o.status.success() && !o.stdout.is_empty() => Ok(String::from_utf8(o.stdout)?.trim().to_string()),
        _ if cfg!(windows) => bail!("no key for {vendor}: add {var}=... to the .env file next to paraglide.exe, or run  setx {var} \"your key\"  and start Paraglide again"),
        _ => bail!(
            "no key for {vendor}: add {var}=... to the .env file next to Paraglide, or store it once with\n  secret-tool store --label='Paraglide {vendor}' service paraglide provider {vendor}"
        ),
    }
}

fn pasted() -> &'static std::sync::Mutex<Vec<(String, String)>> {
    static K: std::sync::OnceLock<std::sync::Mutex<Vec<(String, String)>>> = std::sync::OnceLock::new();
    K.get_or_init(Default::default)
}

/// Keep a key pasted into the settings panel: the system keyring on Linux (secret-tool), the user
/// environment on Windows (as setx does). Used at once, and on every later start.
pub fn store_key(vendor: &str, key: &str) -> Result<()> {
    let var = format!("{}_API_KEY", vendor.to_uppercase());
    #[cfg(target_os = "linux")]
    {
        use std::io::Write;
        let mut c = std::process::Command::new("secret-tool")
            .args(["store", &format!("--label=Paraglide {vendor}"), "service", "paraglide", "provider", vendor])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .context("secret-tool (libsecret-tools) is needed to keep the key")?;
        c.stdin.take().context("secret-tool stdin")?.write_all(key.as_bytes())?; // the key never goes on a command line
        anyhow::ensure!(c.wait()?.success(), "the keyring did not take the key (is it unlocked?); add {var}=... to .env instead");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let ok = std::process::Command::new("setx").args([&var, key]).creation_flags(0x0800_0000).stdout(std::process::Stdio::null()).status()?.success();
        anyhow::ensure!(ok, "could not save {var}; add it to the .env file next to paraglide.exe instead");
    }
    let mut k = pasted().lock().unwrap();
    k.retain(|(v, _)| v != vendor);
    k.push((vendor.to_string(), key.to_string()));
    Ok(())
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
}

pub struct Streamed {
    pub first_token: Duration,
    pub first_line: Duration,
    pub text: String,
}

pub struct Reply {
    pub text: String,
    pub latency: Duration,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

impl Client {
    pub fn new() -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()?;
        Ok(Self { http })
    }

    fn body(spec: &Spec, system: &str, user: &str, jpeg: Option<&[u8]>, max_tokens: u32, stream: bool) -> Value {
        use base64::Engine;
        let mut content = vec![json!({"type": "text", "text": user})];
        if let Some(j) = jpeg {
            let b64 = base64::engine::general_purpose::STANDARD.encode(j);
            content.push(json!({"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}}));
        }
        let mut body = json!({
            "model": spec.model,
            "temperature": 0,
            "max_tokens": max_tokens,
            "stream": stream,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": content},
            ],
        });
        if let Some(r) = &spec.route {
            body["provider"] = json!({"order": [r], "allow_fallbacks": false});
        }
        // Speed over deliberation: switch thinking off where the vendor allows it.
        match spec.vendor.as_str() {
            // gpt-oss can't switch thinking off: "low" is its least.
            "groq" if spec.model.contains("gpt-oss") => body["reasoning_effort"] = json!("low"),
            "groq" => body["reasoning_effort"] = json!("none"),
            // Gemini 3.x on OpenRouter refuses "off"; ask for the least thinking it allows.
            "openrouter" if spec.model.contains("gemini") => body["reasoning"] = json!({"effort": "minimal"}),
            "openrouter" => body["reasoning"] = json!({"enabled": false}),
            _ => {}
        }
        body
    }

    /// POST with retries on 429/5xx. Returns the successful response and when its attempt started.
    async fn post(&self, vendor: &str, path: &str, req: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder) -> Result<(reqwest::Response, Instant)> {
        let key = key(vendor)?;
        let mut attempt = 0;
        loop {
            let t = Instant::now();
            let resp = req(self.http.post(format!("{}/{path}", base_url(vendor)?)).bearer_auth(&key)).send().await?;
            let status = resp.status();
            if status.is_success() {
                return Ok((resp, t));
            }
            let wait = resp
                .headers()
                .get("retry-after")
                .and_then(|h| h.to_str().ok()?.parse::<f64>().ok())
                .unwrap_or(2f64.powi(attempt + 1));
            let v: Value = resp.json().await.unwrap_or(Value::Null);
            if (status.as_u16() == 429 || status.is_server_error()) && attempt < 6 {
                attempt += 1;
                tokio::time::sleep(Duration::from_secs_f64(wait.min(60.0))).await;
                continue;
            }
            bail!("{status}: {}", v["error"]["message"].as_str().or(v["error"].as_str()).unwrap_or("error"));
        }
    }

    /// One non-streaming chat call with an optional JPEG; only the successful attempt is timed.
    pub async fn chat(&self, spec: &Spec, system: &str, user: &str, jpeg: Option<&[u8]>) -> Result<Reply> {
        let body = Self::body(spec, system, user, jpeg, 256, false);
        let (resp, t) = self.post(&spec.vendor, "chat/completions", |r| r.json(&body)).await?;
        let v: Value = resp.json().await?;
        let latency = t.elapsed();
        Ok(Reply {
            text: v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string(),
            latency,
            tokens_in: v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
            tokens_out: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
        })
    }

    /// Streaming chat: time to first token and to the first complete line. With `lines`, each
    /// complete line is sent as soon as it arrives (the channel closes when the reply ends).
    pub async fn chat_stream(
        &self,
        spec: &Spec,
        system: &str,
        user: &str,
        jpeg: Option<&[u8]>,
        lines: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    ) -> Result<Streamed> {
        let body = Self::body(spec, system, user, jpeg, 256, true);
        let (mut resp, t) = self.post(&spec.vendor, "chat/completions", |r| r.json(&body)).await?;
        let (mut buf, mut text) = (String::new(), String::new());
        let (mut first_token, mut first_line, mut sent) = (None, None, 0);
        while let Some(chunk) = resp.chunk().await? {
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(nl) = buf.find('\n') {
                let line: String = buf.drain(..=nl).collect();
                let Some(data) = line.trim().strip_prefix("data:") else { continue };
                let Ok(v) = serde_json::from_str::<Value>(data.trim()) else { continue };
                if let Some(d) = v["choices"][0]["delta"]["content"].as_str() {
                    if !d.is_empty() && first_token.is_none() {
                        first_token = Some(t.elapsed());
                    }
                    text.push_str(d);
                    if first_line.is_none() && text.trim_start().contains('\n') {
                        first_line = Some(t.elapsed());
                    }
                    while let Some(nl) = text[sent..].find('\n') {
                        if let Some(tx) = &lines {
                            let _ = tx.send(text[sent..sent + nl].to_string());
                        }
                        sent += nl + 1;
                    }
                }
            }
        }
        if let Some(tx) = &lines {
            if !text[sent..].trim().is_empty() {
                let _ = tx.send(text[sent..].to_string());
            }
        }
        let total = t.elapsed();
        Ok(Streamed { first_token: first_token.unwrap_or(total), first_line: first_line.unwrap_or(total), text })
    }

    /// Speech to text through an OpenAI-compatible /audio/transcriptions endpoint.
    pub async fn transcribe(&self, vendor: &str, model: &str, wav: Vec<u8>) -> Result<(String, Duration)> {
        let (resp, t) = self
            .post(vendor, "audio/transcriptions", |r| {
                let part = reqwest::multipart::Part::bytes(wav.clone()).file_name("audio.wav").mime_str("audio/wav").unwrap();
                r.multipart(
                    reqwest::multipart::Form::new()
                        .part("file", part)
                        .text("model", model.to_string())
                        .text("language", "en")
                        .text("temperature", "0")
                        .text("response_format", "json"),
                )
            })
            .await?;
        let v: Value = resp.json().await?;
        Ok((v["text"].as_str().unwrap_or_default().trim().to_string(), t.elapsed()))
    }

    /// Any Jev request (text state): returns the `answers` object and the latency.
    pub async fn jev(&self, model: &str, state: impl serde::Serialize, questions: Value) -> Result<(Value, Duration)> {
        let body = json!({"model": model, "state": state, "questions": questions});
        let (resp, t) = self.post("jev", "decisions", |r| r.json(&body)).await?;
        let v: Value = resp.json().await?;
        Ok((v["answers"].clone(), t.elapsed()))
    }

    /// Jev `box` question: where is the described target? Returns its centre as fractions
    /// of the image (x, y) and the box confidence.
    pub async fn jev_box(&self, model: &str, instruction: &str, jpeg: &[u8]) -> Result<((f64, f64), Option<f64>, Duration)> {
        use base64::Engine;
        let b64 = base64::engine::general_purpose::STANDARD.encode(jpeg);
        let body = json!({
            "model": model,
            "state": [
                "A computer screenshot. The user wants to click a user interface element.",
                {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}},
            ],
            "questions": {
                "target": {"type": "box", "instructions": format!("The element to click for: {instruction}")},
            },
        });
        let (resp, t) = self.post("jev", "decisions", |r| r.json(&body)).await?;
        let v: Value = resp.json().await?;
        let latency = t.elapsed();
        let b = &v["answers"]["target"]["box"];
        let f = |k: &str| b[k].as_f64().with_context(|| format!("no box.{k} in reply: {}", v["answers"]));
        let centre = ((f("left")? + f("right")?) / 2.0, (f("top")? + f("bottom")?) / 2.0);
        Ok((centre, v["answers"]["target"]["confidence"].as_f64(), latency))
    }

    /// Model ids the vendor lists (to pick candidates).
    /// OpenRouter's view of the key: (spent, limit) in dollars; limit None = no limit.
    pub async fn openrouter_credit(&self) -> Result<(f64, Option<f64>)> {
        let resp = self.http.get("https://openrouter.ai/api/v1/key").bearer_auth(key("openrouter")?).send().await?;
        anyhow::ensure!(resp.status().is_success(), "OpenRouter refused the key ({})", resp.status());
        let v: Value = resp.json().await?;
        Ok((v["data"]["usage"].as_f64().unwrap_or(0.0), v["data"]["limit"].as_f64()))
    }

    pub async fn models(&self, vendor: &str) -> Result<Vec<String>> {
        let v: Value = self
            .http
            .get(format!("{}/models", base_url(vendor)?))
            .bearer_auth(key(vendor)?)
            .send()
            .await?
            .json()
            .await?;
        let mut ids: Vec<String> =
            v["data"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_str().map(String::from)).collect();
        ids.sort();
        Ok(ids)
    }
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

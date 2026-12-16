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
        let coords = coords.unwrap_or(if vendor == "gemini" || model.contains("gemini") { Coords::Norm1000 } else { Coords::Pixels });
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

fn base_url(vendor: &str) -> Result<&'static str> {
    Ok(match vendor {
        "groq" => "https://api.groq.com/openai/v1",
        "gemini" => "https://generativelanguage.googleapis.com/v1beta/openai",
        "openrouter" => "https://openrouter.ai/api/v1",
        "cerebras" => "https://api.cerebras.ai/v1",
        "openai" => "https://api.openai.com/v1",
        _ => bail!("unknown vendor {vendor} (groq, gemini, openrouter, cerebras, openai)"),
    })
}

/// Env var first (GROQ_API_KEY ...), then `secret-tool lookup service paraglide provider <vendor>`.
pub fn key(vendor: &str) -> Result<String> {
    let var = format!("{}_API_KEY", vendor.to_uppercase());
    if let Ok(k) = std::env::var(&var) {
        if !k.is_empty() {
            return Ok(k);
        }
    }
    let out = std::process::Command::new("secret-tool")
        .args(["lookup", "service", "paraglide", "provider", vendor])
        .output();
    match out {
        Ok(o) if o.status.success() && !o.stdout.is_empty() => Ok(String::from_utf8(o.stdout)?.trim().to_string()),
        _ => bail!(
            "no key for {vendor}: add {var}=... to Paraglide/.env, or store it once with\n  secret-tool store --label='Paraglide {vendor}' service paraglide provider {vendor}"
        ),
    }
}

pub struct Client {
    http: reqwest::Client,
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

    /// One non-streaming chat call with an optional JPEG.
    pub async fn chat(&self, spec: &Spec, system: &str, user: &str, jpeg: Option<&[u8]>) -> Result<Reply> {
        use base64::Engine;
        let mut content = vec![json!({"type": "text", "text": user})];
        if let Some(j) = jpeg {
            let b64 = base64::engine::general_purpose::STANDARD.encode(j);
            content.push(json!({"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}}));
        }
        let mut body = json!({
            "model": spec.model,
            "temperature": 0,
            "max_tokens": 256,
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
            "groq" => body["reasoning_effort"] = json!("none"),
            "openrouter" => body["reasoning"] = json!({"enabled": false}),
            _ => {}
        }
        let key = key(&spec.vendor)?;
        // Retry rate limits and overloads; only the successful attempt is timed.
        let mut attempt = 0;
        let (v, latency) = loop {
            let t = Instant::now();
            let resp = self
                .http
                .post(format!("{}/chat/completions", base_url(&spec.vendor)?))
                .bearer_auth(&key)
                .json(&body)
                .send()
                .await?;
            let status = resp.status();
            let wait = resp
                .headers()
                .get("retry-after")
                .and_then(|h| h.to_str().ok()?.parse::<f64>().ok())
                .unwrap_or(2f64.powi(attempt + 1));
            let v: Value = resp.json().await.unwrap_or(Value::Null);
            let latency = t.elapsed();
            if status.is_success() {
                break (v, latency);
            }
            if (status.as_u16() == 429 || status.is_server_error()) && attempt < 6 {
                attempt += 1;
                tokio::time::sleep(Duration::from_secs_f64(wait.min(60.0))).await;
                continue;
            }
            bail!("{status}: {}", v["error"]["message"].as_str().unwrap_or("error"));
        };
        Ok(Reply {
            text: v["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_string(),
            latency,
            tokens_in: v["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
            tokens_out: v["usage"]["completion_tokens"].as_u64().unwrap_or(0),
        })
    }

    /// Model ids the vendor lists (to pick candidates).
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

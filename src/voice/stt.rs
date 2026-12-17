//! Local speech-to-text: Whisper (whisper.cpp) on the GPU, models in ./models.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};

pub(crate) const RATE: usize = 16_000;

pub(crate) struct Local {
    ctx: whisper_rs::WhisperContext,
    /// Words to bias recognition towards (Whisper's initial prompt), e.g. product names.
    pub(crate) prompt: Option<String>,
}

impl Local {
    pub(crate) fn load(model: &str) -> Result<(Self, Duration)> {
        let t = Instant::now();
        Self::load_with(model, true) // flash attention: 129 vs 258 ms, as accurate on 136 real requests
            .map(|ctx| (ctx, t.elapsed()))
    }

    pub(crate) fn load_with(model: &str, flash_attn: bool) -> Result<Self> {
        let mut params = whisper_rs::WhisperContextParameters::default();
        params.flash_attn(flash_attn);
        let ctx = whisper_rs::WhisperContext::new_with_params(&format!("models/ggml-{model}.bin"), params)
            .with_context(|| format!("models/ggml-{model}.bin (see README: download the Whisper model)"))?;
        Ok(Self { ctx, prompt: None })
    }

    pub(crate) fn transcribe(&self, audio: &[f32]) -> Result<(String, Duration)> {
        let t = Instant::now();
        let mut state = self.ctx.create_state()?;
        // PARAGLIDE_LANGUAGE: an ISO 639-1 code (hi, es, fr, de, ...) or "auto"; English by default.
        let lang = crate::agent::understand::language();
        let mut p = whisper_rs::FullParams::new(whisper_rs::SamplingStrategy::Greedy { best_of: 1 });
        p.set_language(if lang == "auto" { None } else { Some(&lang) });
        p.set_n_threads(6);
        p.set_no_context(true);
        if let Some(prompt) = &self.prompt {
            p.set_initial_prompt(prompt);
        }
        p.set_single_segment(true);
        p.set_print_progress(false);
        p.set_print_realtime(false);
        p.set_print_special(false);
        p.set_print_timestamps(false);
        state.full(p, audio)?;
        let text: String = state.as_iter().map(|s| s.to_string()).collect();
        Ok((text.trim().to_string(), t.elapsed()))
    }
}

pub(crate) fn wav_bytes(audio: &[f32]) -> Result<Vec<u8>> {
    let mut cur = std::io::Cursor::new(Vec::new());
    let spec = hound::WavSpec { channels: 1, sample_rate: RATE as u32, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::new(&mut cur, spec)?;
    for s in audio {
        w.write_sample((s.clamp(-1.0, 1.0) * 32767.0) as i16)?;
    }
    w.finalize()?;
    Ok(cur.into_inner())
}

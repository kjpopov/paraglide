# Paraglide: design overview and Phase 1 (proof of concept)

Status: approved by the user · 2026-12-16

## Intent

Paraglide is an open-source alternative to OpenAI Skydive, the voice and screen agent in ChatGPT for macOS ($100–500/mo, macOS only): you say what you want and it operates your computer. It differs from Skydive in four ways:
- it runs on **Linux, Windows and macOS**;
- it works with **any model provider**;
- it is **fast enough to feel like Skydive** on everyday commands;
- it is **small and auditable**: one Rust codebase, one binary, no local server.

Competitor context: Freefall (github.com/walidboulanouar/freefall, MIT) shipped a day after Skydive. It is about 106k lines in three languages. We may borrow ideas, and small pieces of its code with attribution. We do not fork it. See `REVERSE_ENGINEERING.md`.

## How speed is won

Most of the delay is waiting, not computing: waiting for the user to finish speaking, waiting for the full transcript, then waiting for a big model to think. Paraglide attacks the waits, roughly from biggest win to smallest:
1. A rule-based **fast path** for simple commands, with no model call.
2. A **short end-of-speech wait** (Silero VAD).
3. **Fast or local speech-to-text.**
4. **Everything warm:** background capture, open connections, streamed commands that run line by line.
5. **Act before the user finishes speaking**, for safe actions only.
6. Finally, **skip the transcript entirely** with a realtime audio-and-vision model.

## Phases (user decision)

Every phase is committed to git as it goes.

| Phase | What | Detail |
|---|---|---|
| **1. Proof of concept** | Settle the risks that could sink the project, with numbers | this document |
| **2. The 20% that gives 80%** | **Jev-first routing** (rules → Jev choice over the element list → Jev box → LLM chain), always-open mic, fast path, short VAD, everything warm, accessibility element tables, streamed commands, safety gate + Stop, small window, **Linux + Windows** | [phase 2 design](2026-12-16-paraglide-phase2-design.md) |
| **3. The rest** | Change-gated capture, Background mode, streaming partial transcripts and acting before the user finishes speaking (safe actions only), on-screen cursor, batch clicking (300/min), spoken replies, X11 + KDE polish, **macOS**, installers | written after Phase 2 |
| **4. Improvement and innovation** | Realtime mode (audio and screen straight into Gemini Live / OpenAI Realtime) for Skydive parity, then beyond: local/private models, saved routines, other agents driving Paraglide, … | written after Phase 3 |

Testing happens on the Linux dev machine (GNOME 50.5, Wayland, Ryzen 5 5600H, RTX 2050 4 GB) and a Windows 11 VM *(user decision)*.

---

## Phase 1: proof of concept

### The questions it must answer

1. **Can Rust see and click on GNOME Wayland?** Wayland forbids ordinary apps from capturing the screen or injecting input. The only route is the xdg-desktop-portal ScreenCast + RemoteDesktop session (PipeWire frames), plus GlobalShortcuts for a Stop key. If this fails, the Linux plan changes.
2. **Which fast model clicks accurately?** Most fast vision models are poor at exact pixel coordinates. We need the hit rate and the latency of each candidate before choosing a default planner.
3. **Where does the time go?** A per-stage timing breakdown from end of speech to the first input posted, so Phase 2 attacks the biggest wait first.

What Phase 1 settles for Phase 2: the default planner model and its coordinate space, the default speech-to-text (Groq or local whisper.cpp), the VAD silence threshold, whether keeping connections open is worth it, and whether the Wayland portal route holds up.

### Scope

- **Linux (GNOME Wayland) only. Command line only.** No window, no Windows support, no accessibility tables, no fast path, no Jev.
- A throwaway-quality Rust crate in `poc/`, committed. Phase 2 starts from a clean `paraglide` crate and copies only what earned its place.
- Results are committed: raw JSONL in `poc/results/`, plus a written summary with decisions in `poc/RESULTS.md`.

### Pieces

**`poc portal`: see and click (question 1)**
- One combined RemoteDesktop + ScreenCast portal session (`ashpd`). It has a restore token so GNOME asks only once. The token is stored in the platform state directory, never in the repo.
- Frames come from the PipeWire stream (the `pipewire` crate) into a ring buffer that always holds the newest frame. The timestamp records how old the frame is when used.
- Input goes through the portal: absolute pointer motion, button press and release, keyboard keysyms, scroll.
- A **GlobalShortcuts** binding (default Ctrl+Alt+Esc) stops everything.
- Self-test: open a known window, click a target at a known position, and verify through a fresh frame that something changed. Report the frame latency, the input latency and the click error in pixels at 100% scaling and at 200% scaling (if GNOME's fractional scaling is available).

**`poc accuracy`: which model clicks right (question 2)**
- Dataset:
  - about 50 desktop items from a public GUI-grounding set (ScreenSpot-v2 desktop split: screenshot + instruction + target box), downloaded by a script and not committed (check its license before use);
  - about 15 screenshots of this machine's own GNOME apps, with target boxes labelled by hand in a JSON file.
- Candidates are whatever vision models are available at build time:
  - Groq (Llama 4 Scout / Maverick class);
  - Gemini Flash and Flash-Lite (0–1000 grid);
  - Qwen-VL and UI-TARS class models via OpenRouter (pixels);
  - one small OpenAI model via OpenRouter as a reference.
- One prompt per item: "reply with `click X Y` only". Per model it reports the hit rate (inside the box), median pixel error, p50/p95 latency to the reply, and cost per 100 clicks.
- The coordinate space is per model (`pixels` or `norm1000`), as in the Phase 2 design.

**`poc latency`: where the time goes (question 3)**
- Input: about 10 recorded voice commands (WAV, the user's own voice, committed), plus a live-microphone mode.
- Pipeline, each stage timestamped against one monotonic clock:

```
end of speech (ground truth from the WAV) → VAD fires → STT text → planner first token
  → first complete command line → input posted through the portal → screen changed (next frame differs)
```
- What it varies:
  - **VAD silence threshold:** 200 / 300 / 500 / 800 ms (Silero VAD, run in-process).
  - **STT:** Groq `whisper-large-v3-turbo` vs local whisper.cpp (whisper-rs) on CPU and on the GPU (Vulkan, since no CUDA toolkit is installed), small and base models. Word error rate is measured against hand-written transcripts.
  - **Connections:** cold (new TLS connection per call) vs warm (kept open). Measured on this network: a new TLS connection costs about 60–115 ms per provider.
  - **Planner:** the top two models from `poc accuracy`, streamed.
- Output: one waterfall table per configuration (p50/p95 per stage), written to `poc/RESULTS.md`.

**`poc run`: the end-to-end demo**
- `poc run --text "open Firefox and search cats"` or `--voice`: capture → planner (streaming) → parse lines → execute through the portal.
- At most 5 turns and 6 commands per turn, 60 s wall-clock cap.
- **Dry-run unless `--live`.**
- Stop: Ctrl+C, the GlobalShortcuts Stop, or the caps.
- A minimal version of the always-confirm rules applies (quit/close/delete/send keys, newline in typed text, risk words in the label), answered in the terminal.

### Keys

API keys are read from environment variables only (`GROQ_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`). The POC never writes them to files or logs. The user exports them in their shell.

### Done when

- `poc/RESULTS.md` answers all three questions with numbers and states the Phase 2 decisions: default planner and its coordinate space, the STT choice, the VAD threshold, warm vs cold connections, and the Wayland route (works / works with caveats / blocked).
- `poc run --live` completes "open Firefox and search cats" on the dev machine at least 4 times out of 5.
- Everything is committed.

### Left to the builder

The crate layout inside `poc/`, the exact crate versions, how the hand labels are made, and the test vocabulary for the recorded commands.

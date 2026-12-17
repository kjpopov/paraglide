# Phase 1 results

Machine: Arch Linux, GNOME 50.5 on Wayland, one 1920×1080 display at 100% scale, Ryzen 5 5600H, RTX 2050 4 GB.

## Question 1: can Rust see and click on GNOME Wayland? Yes.

Route: one combined RemoteDesktop + ScreenCast portal session (`ashpd` 0.14), frames over PipeWire (`pipewire` 0.10, shared memory, BGRx), input through the portal. Code: `src/platform/linux.rs`, run with `cargo run --release -- portal`.

| Measure | Result |
|---|---|
| First session start (GNOME permission dialog, approved by a person) | 6.7 s |
| Later session starts (restore token, no dialog) | **24 ms** |
| Session start → first frame | **36 ms** |
| Frame rate while the screen changes | **39 fps** (frames are sent on damage only, so a still screen sends none) |
| Pointer move call (D-Bus round trip) | **p50 0.43 ms**, p95 0.59 ms |
| Pointer move → cursor visible in a captured frame | **5/5 seen, p50 5.1 ms** |
| Frame size | 1920×1080 physical = logical (scale 1.00) |

Findings:
- The restore token works (`PersistMode::ExplicitlyRevoked`, set on SelectDevices). GNOME asks once, and later sessions open in ~25 ms. The token lives in `~/.local/state/paraglide/portal-restore-token`, outside the repo.
- Frames must be copied as raw bytes in the PipeWire callback. Converting pixels there in a debug build cut capture to 8.5 fps, which also invalidated the first move-latency measurement.
- Capture only sends frames when the screen changes. Phase 2 must keep the last frame around and treat "no new frame" as "nothing changed", not as stale.
- GNOME shows its screen-sharing indicator in the top bar while the session is open. That's expected and good for trust.

Still to check: clicks and keyboard input (covered by `paraglide run`), the GlobalShortcuts Stop key, fractional scaling (needs `scale-monitor-framebuffer` turned on in GNOME), multi-monitor.

## Question 2: which fast model clicks accurately?

Test: 50 desktop items from ScreenSpot-v2 (Apache-2.0; 25 text targets, 25 icons, Windows and macOS). Screenshot scaled to a long edge of 1280 px, JPEG q80, plus the instruction ("close this window"). The model replies `click X Y`. A hit means the point lands inside the target box. Latency is one non-streamed request over a warm connection, with thinking off or set to minimal. Code: `src/accuracy.rs`. Raw replies: `results/accuracy-*.jsonl`.

| Model | Coordinates | Hit rate | Median miss distance | Latency p50 / p95 |
|---|---|---|---|---|
| `openrouter:anthropic/claude-haiku-5.5` | pixels | **100%** (icons 25/25, text 25/25) | 3 px | 1784 / 2517 ms |
| `openrouter:google/gemini-3.5-flash-lite` | 0–1000 | **98%** (25/25, 24/25) | 6 px | 1670 / 1887 ms |
| `openrouter:openai/gpt-5.6-luna` | pixels | **92%** (21/25, 25/25) | 4 px | 1380 / 1917 ms |
| `openrouter:google/gemini-3.8-flash` | 0–1000 | 90% (23/25, 22/25) | 3 px | 4267 / 14113 ms |
| `gemini:gemini-3.5-flash-lite` (Google direct, free tier) | 0–1000 | 88% (21/25, 23/25) | 8 px | 4130 / 5903 ms |
| **`jev:typesafe/jev-1.14`** (box question, via OpenRouter) | box | **84%** (icons 17/25, **text 25/25**) | 20 px | **1007 / 1188 ms** |
| `openrouter:bytedance/ui-tars-1.5-7b` | pixels | 66% (11/25, 22/25) | 24 px | 1282 / 1643 ms |
| `groq:qwen/qwen3.8-27b` | pixels | 20% | | ~500 ms |
| `openrouter:qwen/qwen3.8-27b+cerebras` | pixels | 18% | 224 px | 1152 / 1818 ms |
| `openrouter:qwen/qwen3.8-27b+cerebras` | 0–1000 | 16% | 276 px | 1023 / 1569 ms |

**Jev, choosing from an element list with no image** (the Phase 2 accessibility-table path; 20 browser elements, 6 requests run twice, via OpenRouter, new connection per call): **12/12 correct, p50 627 ms, max 696 ms, $0.000036 per decision.** It was only unsure (confidence 0.6) when two search fields both matched.

Findings:
- **The fastest hosts serve the worst clicker.** Qwen 3.8 27B (the only vision model on Groq) misses about 80% of clicks on either coordinate grid, on Groq and Cerebras alike. Speed is useless if the click lands in the wrong place.
- **Jev is the fastest accurate pointer** (about 1.0 s, 84%). It is perfect on text targets and weak on icons. An image puts Jev into TypeSafe's long-context mode, so it is slower than text-only.
- **Jev's box confidence does not predict misses**: hits are about 84% at every confidence threshold from 0.3 to 0.8. So "low confidence → ask a bigger model" won't work.
- **Text-only Jev choice over the element list is the fastest path to a correct click** (~620 ms, 12/12). This makes Phase 2's accessibility tables even more valuable.
- Gemini 3.5 Flash-Lite via OpenRouter (98%, 1.7 s) is the most accurate fast option for pixel clicks. Through Google's free tier it was 2.5× slower and less reliable.
- Groq's free tier allows **200k tokens per day** for its vision model, which is about 100 screenshot steps. That isn't enough for daily use.
- Gemini 3.x on OpenRouter refuses "reasoning off", so minimal thinking is used. Gemini 3.8 Flash still spent about 170 output tokens on it, hence 4 s.

## Question 3: where does the time go?

Test: 10 recorded voice commands (`voice/`, Bluetooth headset, not committed). Each goes through Silero VAD → speech to text → planner (streamed) → input. Leading Bluetooth wake-up silence is trimmed (the always-open-mic design) and 1.5 s of quiet room noise is added at the end. Code: `src/latency.rs`. Log: `results/logs/latency.log`.

**End of speech** (Silero VAD via `silero-vad-crs`: no ONNX runtime, 0.22 ms of compute per 32 ms chunk):

| Silence threshold | Fires after the last word, p50 / p95 | Cut off mid-request |
|---|---|---|
| 200 ms | 324 / 420 ms | 0/10 |
| 300 ms | 420 / 516 ms | 0/10 |
| 500 ms | 612 / 708 ms | 0/10 |
| 800 ms | 900 / 996 ms | 0/10 |

**Speech to text** (audio up to the 300 ms endpoint):

| STT | Latency p50 / p95 | Word error rate* |
|---|---|---|
| Groq `whisper-large-v3-turbo`, new connection each time | 510 / 653 ms | 66% |
| Groq `whisper-large-v3-turbo`, connection kept open | **420 / 527 ms** | 66% |
| local whisper.cpp `base`, CPU (6 threads) | 704 / 744 ms | 85% |
| local whisper.cpp `small`, CPU (6 threads) | 2505 / 2797 ms | **30%** |
| local whisper.cpp `base`, **GPU** (Vulkan, RTX 2050) | **119 / 137 ms** | 85% |
| local whisper.cpp `small`, **GPU** (Vulkan, RTX 2050) | **279 / 306 ms** | **30%** |

\*The word error rates are **not valid**. The Bluetooth headset dropped the first words of several takes while it woke up. For example, "open a new tab and go to github dot com" contains only "...and go to GitHub". Its call-quality 16 kHz audio also hurts. Latency is valid; accuracy needs a re-recording with the mic already open.

**Planner** (streamed, warm connection, one ScreenSpot screenshot + the true request):

| Planner | First command line p50 / p95 |
|---|---|
| `openrouter:qwen/qwen3.8-27b+cerebras` | 1074 / 1239 ms (but misses ~80% of clicks) |
| `openrouter:openai/gpt-5.6-luna` | 1416 / 2476 ms |
| `openrouter:anthropic/claude-haiku-5.5` | 1564 / 2754 ms |

**End of speech → first action visible** (VAD 300 ms + warm Groq STT + planner + 5.5 ms input):

| Planner | Total p50 / p95 |
|---|---|
| GPT-5.6 Luna | 2170 / 3324 ms |
| Claude Haiku 5.5 | 2403 / 3583 ms |
| *(Jev element choice instead of a planner, estimated: 420 + 420 + ~620 + 5.5)* | *~1.5 s* |
| *(fast-path command, estimated: 420 + 420 + ~1 + 5.5)* | *~0.85 s* |

Findings:
- **The planner is the biggest wait** (1.1–1.6 s, more than half the total). VAD and STT together are about 0.85 s. Input is 5.5 ms.
- **Keeping the connection open saves about 90 ms** per STT call (510 → 420 ms), matching the ~100 ms TLS cost measured on this network.
- **Local Whisper on the GPU beats Groq**: `small` through Vulkan takes 279 ms vs Groq's 420 ms, with the best accuracy of the lot, and it is free and private. On the CPU it takes 2.5 s, so GPU is the default build (`--no-default-features` for CPU only).
- A 200 ms threshold cut no one off on these short commands and saves about 100 ms. Longer requests with pauses still need testing.

## Phase 2 decisions (proposed)

1. **Jev-first routing.** Fast-path rules (~1 ms) → Jev chooses from the accessibility element list with no image (~0.6 s) → Jev box on the screenshot for named text targets (~1.0 s) → an LLM planner only for multi-step plans, typing and icons (GPT-5.6 Luna or Gemini 3.5 Flash-Lite, ~1.4–1.7 s). Jev also answers the quick yes/no checks: risk, request complete, step done.
2. **STT:** local whisper.cpp `small` on the GPU (Vulkan): 279 ms, free, private. Groq `whisper-large-v3-turbo` (420 ms warm) is the fallback for machines without a usable GPU. Accuracy still needs the one-take re-recording (`scripts/record_take.sh`).
3. **VAD:** Silero via `silero-vad-crs`, with a 300 ms silence threshold to start (200 ms for fast-path matches).
4. **Wayland:** the portal route works (question 1).
5. **Not Groq for vision.** Its only vision model can't click accurately, and the free tier's daily token limit is too small.

## Checking "done" (added 2026-12-16)

The planner says `done` too easily: "Let us DeepSeek model" (a mishearing) ended on a sign-in page and was
scored a success. Test set: the final screenshot of 24 real live requests that ended in `done`, labelled
by hand (16 really done, 8 not: wrong page, wrong search words, still loading, misheard). `verify-bench`.

| Checker | Right | Failures missed | False alarms | p50 |
|---|---|---|---|---|
| Jev (choice, screenshot in state) | 18/24 | 1 | 5 | 1063 ms |
| Gemini 3.5 Flash-Lite | 18/24 | 4 | 2 | 1682 ms |
| Claude Haiku 5.5 | 15/24 | 0 | 9 | 1399 ms |

Gemini passes "go to google.com" while a Google results page is showing. Jev catches those. No checker
is good enough to warn on, so Jev runs in the background after a live `done` (no added wait) and only
lowers that episode's reward from 1 to 0: it no longer counts as a success for hints or replay, but it
is not marked a failure either. Small set: re-run when more sessions are logged.

## Understanding instead of phrasing rules (added 2026-12-16)

The hand-written rules broke on real speech ("search on google for deepseek" searched for "google
for deepseek"). They are replaced by one text-only model call that turns what you said into
commands, `look "goal"` (needs the screen), `wait` (unfinished) or `ignore`. `understand-bench`,
40 cases (bench/understand.json): real phrasings from the session logs, unfinished sentences,
filler, multi-step and screen tasks, risky requests.

| Model | Right | First line p50 | p90 |
|---|---|---|---|
| Qwen 3.8 27B on Cerebras (chosen) | 40/40 | 728 ms | 922 ms |
| Gemini 3.5 Flash-Lite (fallback) | 40/40 | 1113 ms | 1336 ms |
| DeepSeek V4.1 Flash-1214 :nitro | 38/40 | 840 ms | 1126 ms |
| DeepSeek V4.1 Flash-1214 | 38/40 | 1027 ms | 1568 ms |
| GPT-5.6 Luna | 36/40 | 1056 ms | 1160 ms |

DeepSeek V4.1 Flash-1214 as the screenshot planner: 82% on ScreenSpot (Norm1000), 76% (pixels),
1.3 s p50; Gemini 3.5 Flash-Lite stays (98%).

The understanding runs on the live transcript while you talk; when the final words match, it is
ready at once ("search on google for deepseek": action 0.89 s after you stop). Otherwise a simple
command takes about 1.3 s after you stop (speech-to-text 0.3 s + understanding 0.7 s), against
0.6 s for the old rules, which were wrong too often.

## Where the time goes after you stop talking

From the live session logs after interruptions landed (77 requests):

| Step | p50 | p90 |
|---|---|---|
| Silence that ends a request (300 ms) + waiting for the main loop | 408 ms | 1213 ms |
| Speech-to-text (Whisper small, Vulkan) | 272 ms | 492 ms |
| Understanding, when not already done while you spoke | 750 ms | 1023 ms |
| **End of speech to first action** | **2386 ms** | **3267 ms** |

Speech-to-text is about a tenth of it. Before interruptions, speech said while a request ran
waited for that request to finish (p90 12.6 s); that is fixed.

`stt-bench` replays the 136 saved requests through Whisper settings, against the standard one:

| Setting | p50 | p90 | Same words as standard |
|---|---|---|---|
| Standard attention | 258 ms | 298 ms | (reference) |
| **Flash attention** (chosen) | **129 ms** | **164 ms** | 122/136 |
| Window cut to the clip's length (`audio_ctx` +128) | 80 ms | 146 ms | 72/136 (29% of words off) |

Flash attention's differences go both ways ("DeepSeek" right where standard heard "DeepSeq",
"VS Gold" where standard got "VS Code"), so it halves the time at about the same accuracy.
Cutting the window is not worth its errors.

## Understanding while you talk

The background understanding used to start from the last mid-speech partial transcript, which
usually missed your last word, so its text rarely matched what you finally said and the model was
asked again after you stopped. Now a transcript is also taken 64 ms into each silence: it is
understood at once (overlapping the 300 ms end-of-speech wait), and when nothing more is said it
is the final transcript too, so speech-to-text doesn't run again.

Replaying 12 of the saved requests through the mic path (`PARAGLIDE_MIC_WAV`, dry run):

| | Before | After |
|---|---|---|
| Understanding ready when you stop | 5/13 | 11/13 |
| End of speech to commands known, p50 | 1178 ms | 1036 ms |
| Final speech-to-text pass | every request (~145 ms) | skipped in 11/13 |

What's left is mostly the model call itself (~0.7 s on Cerebras), which can only start once the
words are known.

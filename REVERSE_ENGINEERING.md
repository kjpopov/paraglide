# Teardown: OpenAI Skydive and Freefall

Researched 2026-12-16. Skydive is closed source, so its section is pieced together from launch coverage. Freefall is open source, so its section comes from reading the code at commit `e369e3e`.

---

## 1. OpenAI Skydive (closed source, launched 2026-12-14)

A ChatGPT desktop feature for macOS: you talk or type, and the model watches the screen and clicks, types and switches apps.

### What is publicly known
| Area | Detail |
|---|---|
| Model | GPT-6.1 Terra, not user-selectable |
| Input | Continuous **live video** of the whole desktop plus **raw mic audio tokens**, not screenshots. This lets it act before you finish speaking. |
| Output | Its own cursor clicks, types and scrolls. No pinch or zoom. |
| Speed | "10x+" vs the old computer use. 17x (Default) / 26x (Fastest) response time. OSWorld 2.1: ~2 min vs ~11 min per task, with "similar" accuracy (no number published) |
| Speed knobs | Model speed: Default / Fastest (Pro 500 only). Action speed: Deliberate / Balanced / Fast |
| Safety | Two tiers: fast probes on every token, then a reasoning monitor, and either can block. Pauses a few seconds before sending or deleting. Esc twice stops it. Moving the mouse pauses it ("some actions may continue") |
| Retention | No raw video or audio is stored and nothing is used for training. Flagged sessions keep a transcript, a text screen summary and an action log (30 days per one source) |
| Permissions | Screen Recording, Accessibility, Mic (optional). macOS 26+. No Windows yet |
| Plans | Pro 100/200/500 and Business Premium. Hourly allowance (5 h / 10 h / 25 h a week). Time counts while it listens, even in silence. Pro is not available in the EEA, UK or Switzerland |
| Gaps | No admin switch, no admin action log, no per-app or per-window blackout (it sees every monitor) |

### Inferred internals (not confirmed by OpenAI)
- **Speed comes from the model being native to the stream**, not from tricks in the client. A realtime omni model takes the video and audio tokens directly, so there is no separate STT → planner → screenshot round trip. The main delay left is the apps themselves ("the thing you're waiting for is the computer").
- **How it acts is unknown.** Its predecessor (Codex Computer Use) leaned on the accessibility tree. Skydive probably mixes AX actions with pixel clicks driven from the video.
- **Safety probes on every token** means a classifier runs next to decoding and can veto an action token before it reaches the client. That is how it blocks actions without adding a separate round trip.
- It needs macOS 26, probably for newer ScreenCaptureKit streaming or the "Device Control" permission name.

---

## 2. Freefall (`walidboulanouar/freefall`, open source, MIT)

Pitched as "the #1 open-source alternative to OpenAI Skydive". Context matters here:
- **The repo was created 2026-12-15 00:03 UTC, the day after Skydive launched.** By 2026-12-16 it had ~10.6k stars, 1.9k forks, 748 open issues and **~106k lines** (Python, Swift and Rust, with Windows MSI and Linux AppImage packaging).
- That much code in ~30 hours is almost certainly machine-generated or imported from an older private repo. It also ships SEO landing pages (`docs/best-openai-skydive-alternatives`, `freefall-vs-openai-skydive`, …).
- The DMG is **unsigned**, and the install path is `curl … | sh`. Read the code before you run it.

### Architecture: the opposite design from Skydive
Skydive is one native audio-video model. Freefall is a **pipeline of ordinary models plus a lot of deterministic engineering** that makes up for not having one.

```
Swift menu-bar app (client)  ──WebSocket ws://127.0.0.1:8765/v1/session──▶  Python "brain"
  ScreenCaptureKit frames (JPEG)                                              STT → planner LLM (streams text lines)
  mic PCM16 24 kHz                                                            decider (fast, typed yes/no / score)
  AX element table of target app                                             safety gate → command → client executor
◀── command lines / confirm requests / voice out ───────────────────────────
```

| Piece | Where | How it works |
|---|---|---|
| Wire protocol | `protocol/freefall-protocol.v1.json` | JSON envelope `{type,id,session,ts,data}`. Binary frames have a 13-byte header `>BdI` (kind, ts, seq). Kinds: 1 = JPEG frame, 2 = mic PCM16 24 kHz, 3 = voice out |
| Capture | `capture/gate.py`, `config.py` | 4 fps, long edge 1280 px, JPEG q70. **Change gate**: a 96×60 grayscale thumbnail, mean abs diff ≥ 1.5. A heartbeat frame every 2 s. Only changed frames go to the model |
| Planner | `brain/loop.py`, `brain/prompt.py` | Any `vendor:model` (OpenAI, Anthropic, Gemini, OpenRouter, Ollama, …), all as thin HTTP clients. The model writes **one command per line**, and each line is parsed and **run while the model is still streaming**. At most 6 commands per turn, then a fresh screenshot |
| Command grammar | `commands.py` | `click X Y`, `type "…"`, `press cmd+l`, `drag`, `scroll`, `wait`, `inspect X Y W H` (zoom), `press #N` / `type #N` (accessibility element by index), `open "Safari"`, `say`, `done`, `task add`, plus overlay ink (`box`, `arrow`, `answer`) |
| Instant commands | `instant.py` | "scroll down", "next tab", "zoom in", "open Safari" and similar are regex-matched and run in about 1 ms with **no model call** |
| Decider | `decide/` | Bounded questions on a fast or cheap model: *addressed to agent?*, *step done?*, *risk score*, *needs replan?*. Falls back to an offline heuristic |
| Safety gate | `safety/gate.py` | 1) hard deny (dangerous shell text, `sudo` typed into a terminal), 2) always confirm (delete, quit or close, send shortcuts, typed newlines), 3) decider risk ≥ 0.6, 4) a "risky word" floor (an element named Send/Delete/Pay always asks). A fast path skips the decider for plain typing into named text fields |
| Executor | `app/Sources/FreefallClient/Executor.swift`, `EventPoster.swift` | **Background mode**: AX first (`kAXPressAction`, set focus, insert text, then read `AXValue` back), else `CGEvent.postToPid` to the target app, so the real pointer never moves. **Drive mode**: HID CGEvents on the real mouse. **Dry-run** and **Guide** never post input |
| Interrupts | `safety/killswitch.py`, `act/interrupt.py` | Esc twice within 1 s stops everything. Touching the mouse or keyboard pauses it in Drive or Dry-run |
| Live mode | `live/` | The closest thing to Skydive: a single realtime model (Gemini Live / OpenAI Realtime) at about 1 fps while you talk. It calls the tools `act`, `find`, `check`, `say` and `task` |
| Prompt-injection hygiene | `brain/prompt.py` | Screen and AX text is declared untrusted. User notes are stripped of chat-template and role markers |
| Telemetry | `clock.py`, `telemetry.py` | Six clocks per action (observe, transport, inference, dispatch, app response, feedback), written to local JSONL |
| Extras | `mcp/`, `server/` | `freefall mcp` exposes it to other agents, and `freefall serve` runs the brain headless |

### Measured speed (its own offline bench, with stub models at 1200 ms TTFT)
The search task takes about 2.0 s p50 from end of speech to the first action, and instant scroll about 0.9 s. These are **simulated** numbers. With real models it depends on the provider's TTFT plus STT. It cannot match Skydive's native streaming without a realtime model (Live mode).

---

## 3. Side by side

| | Skydive | Freefall |
|---|---|---|
| Perception | Native video stream into one model | Change-gated JPEGs + AX tree + STT text |
| Planning | Same model, end to end | Planner LLM writes text lines. A separate fast decider handles quick yes/no judgments |
| Acting | Own cursor (AX vs pixel unknown) | AX first in Background mode, `postToPid`, or HID in Drive mode |
| Latency trick | The model itself | Streaming line execution, instant regex commands, the change gate, target shown while the safety check runs |
| Safety | Server-side token probes + monitor | Client and brain rule gate + decider risk score + confirmation pill |
| Privacy | Cloud, no blackout zones | Any provider or a local model. Private mode captures one app only. Local Whisper |
| Platforms | macOS 26+ | macOS 14+, plus Windows and Linux previews |
| Cost | $100–500/mo with hourly caps | Free + your own API spend |

## 4. If you're building your own (Paraglide?)
The ideas worth taking from Freefall, roughly from most to least useful:
1. **Stream-execute line commands**: run each line as soon as it parses, rather than waiting for a JSON tool call.
2. **Accessibility element table with `#N` references**: far more reliable than pixel guessing. Check the element again right before acting.
3. **Change-gated capture** (thumbnail diff + heartbeat) to cut tokens.
4. **Separate cheap decider** for yes/no or score questions, kept out of the planner.
5. **Instant regex commands** that skip the model for trivial intents.
6. **Background mode via AX + `CGEventPostToPid`** so the user keeps their own pointer.
7. **Layered safety gate**: deny rules → always-confirm combos → model risk score → a floor of risky words.

What can't be copied cheaply: Skydive's latency comes from a native audio-video model. The closest open equivalent is a realtime API (Gemini Live / OpenAI Realtime) with tool calls, which is Freefall's "Live mode".

Sources: venturebeat.com (Skydive launch), datacamp.com/blog/openai-skydive, vanja.io/chatgpt-skydive, captaincompliance.com (Skydive privacy), github.com/walidboulanouar/freefall.

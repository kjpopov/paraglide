# Paraglide

An open-source voice computer-use agent: you say something, and your computer does it.
Rust, for Linux and Windows first, then macOS. Inspired by OpenAI's Skydive.

**Status: Phase 1 proof of concept** (`poc/`). The plan is in
[docs/superpowers/specs](docs/superpowers/specs/2026-12-16-paraglide-design.md), and the
measurements behind each design choice are in [poc/RESULTS.md](poc/RESULTS.md).

## Try the proof of concept (Linux, GNOME on Wayland)

Needs Rust, PipeWire, a Vulkan GPU driver (for local speech-to-text), and an OpenRouter key.

```sh
cp .env.example .env                      # then fill in OPENROUTER_API_KEY
cd poc
curl -L -o models/ggml-small.bin https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin
cargo run --release -- run                # dry-run: shows what it would do
cargo run --release -- run --live         # really clicks and types
```

The first run asks GNOME for permission to share the screen and control input. After that:

- **Just speak.** The mic is always listening and transcribes as you talk. In
  "open brave **and** search for cats", the first part runs while you are still speaking; the
  rest runs 300 ms after you stop. Speaking again interrupts what it is doing. You can also type.
- **Simple commands run instantly** without a model: `open firefox`, `scroll down`,
  `type hello`, `press ctrl+l`. Anything else goes to the screenshot agent.
- **Risky actions ask first.** Sending, deleting, paying and the like wait for you to say "yes".
- **Kill switch:** move the mouse into any screen corner.

## It learns from every session

Each live request is scored: +1 when it finishes, -1 when it loops, hits a limit, errors or you
stop it, -0.5 when you interrupt it. Saying the same thing again within 15 s marks the last try as
failed, and you can say "that's wrong" or "good job" to score it yourself.

- **Accuracy:** the model is shown the steps that worked, and those that failed, for similar requests.
- **Speed:** a request that worked twice the same way (without clicking by position) is replayed
  next time without calling the model.
- `cargo run --release -- stats` shows success rate, speed and replays per session.

This is learning from experience, not retraining the model; the scored history in
`~/.local/state/paraglide/memory.jsonl` is also the dataset for fine-tuning later.

## What it records

Paraglide logs every request so it can be measured and improved. The log stays on your machine:
`~/.local/state/paraglide/logs/<session>/` holds `events.jsonl` (what you said, the model's
replies, every action and timing), the audio of each request, and the screenshots sent to the
model. `memory.jsonl` next to it holds the scored requests. Delete either at any time. It is never uploaded and never belongs in git.

Screenshots and your request **are** sent to the model provider you configure (OpenRouter by
default). Speech-to-text runs locally.

## License

Not chosen yet. Until a license is added, all rights are reserved.

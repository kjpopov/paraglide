<p align="center">
  <img src="assets/logo.svg" width="128" alt="Paraglide logo">
</p>

<h1 align="center">Paraglide</h1>

<p align="center">
  Say what you want. Your computer does it.<br>
  The open-source OpenAI Skydive alternative for Linux and Windows:<br>
  a voice computer-use agent, in Rust, built for speed.
</p>

<p align="center">
  <img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue">
  <img alt="Status: proof of concept" src="https://img.shields.io/badge/status-proof%20of%20concept-orange">
</p>

<p align="center"><img src="assets/ui.png" width="900" alt="The Paraglide app: a sidebar with status, session numbers and history, and a feed of requests with their steps, answers and timings"></p>

Paraglide listens all the time, transcribes on your machine as you talk, and acts on your
desktop. "Open Brave and search for the latest DeepSeek model" starts opening Brave while
you're still talking. Simple commands run about **1 s after you stop talking**. Anything that needs
the screen goes to a screenshot agent that looks, acts and checks.

It's an open alternative to voice computer-use agents like OpenAI's Skydive, and isn't
affiliated with OpenAI. Linux first (GNOME on Wayland), Windows as a preview, macOS later.

**Website: [priyanshusaini105.github.io/paraglide](https://priyanshusaini105.github.io/paraglide/)** ·
**Status: public beta (v0.1).** Every design choice is backed by a measurement in
[bench/RESULTS.md](bench/RESULTS.md).

## Download

**One line.** It installs Paraglide and the speech model, and adds it to your app menu (run it
again to upgrade; your model and `.env` stay):

```sh
curl -fsSL https://priyanshusaini105.github.io/paraglide/install.sh | sh        # Linux
```

```powershell
irm https://priyanshusaini105.github.io/paraglide/install.ps1 | iex             # Windows (PowerShell)
```

Then open Paraglide and paste your OpenRouter key in Settings (the gear) the first time.

**Or by hand.** Builds for Linux and Windows are on the [releases page](https://github.com/priyanshusaini105/paraglide/releases).
Unpack one, then in that folder:

1. Download the speech model into `models/`:
   [ggml-small.bin](https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin) (466 MB).
2. Set your OpenRouter API key (see [Your API key](#your-api-key) below).
3. Run `paraglide` (or `paraglide.exe`) from that folder: the window opens in dry run.
   `paraglide ui --live` really clicks and types.
4. Something not working? `paraglide doctor` checks the speech model, your key (and whether it's
   over its spending limit), the microphone and the desktop, and says how to fix what's missing.

- **Linux** (GNOME on Wayland) needs PipeWire, WebKitGTK 4.1 and a Vulkan GPU driver.
  Built on Ubuntu 24.04.
- **Windows 10/11 is a preview:** it builds and its parts are in place (screen capture, mouse
  and keys through SendInput, the default microphone), but it hasn't been tried on a real
  Windows desktop yet. It needs a GPU driver with Vulkan (any current NVIDIA, AMD or Intel
  driver) and the WebView2 runtime (part of Windows 11). Reports welcome.

## Your API key

Paraglide needs one key: an [OpenRouter](https://openrouter.ai) API key (openrouter.ai →
Keys). Understanding what you said, the screen agent and the done-check all go through
OpenRouter. Paraglide never ships with a key, and yours never goes into git, a release or a
log: it's read when the app starts and sent only to OpenRouter.

Set it in any one of these ways:

**A `.env` file (simplest).** In the Paraglide folder, copy `.env.example` to `.env` and fill
in the one line:

```
OPENROUTER_API_KEY=sk-or-v1-...
```

Then start Paraglide from that folder: `./paraglide` on Linux, or double-click `paraglide.exe`
on Windows (it starts in its own folder). Paraglide looks for `.env` in the folder it's started
from and the folders above it, and for `models/` in the folder it's started from. Started from
anywhere else (for example a shortcut), it won't find them.

**An environment variable.** Set it once, for every folder:

```sh
export OPENROUTER_API_KEY=sk-or-v1-...          # Linux: add it to ~/.bashrc to keep it
```

```bat
setx OPENROUTER_API_KEY "sk-or-v1-..."          :: Windows: then open a new terminal
```

**The keyring (Linux).** Keeps the key out of plain-text files: this asks for the key and
stores it in the GNOME keyring.

```sh
secret-tool store --label='Paraglide openrouter' service paraglide provider openrouter
```

An environment variable wins over `.env`, and `.env` over the keyring. Other providers (Groq,
Cerebras, Gemini, OpenAI, Anthropic) are optional and set the same way with their own names
(`GROQ_API_KEY`, ...). Models on your own machine need no key: `--planner ollama:qwen3.5-vl`,
`lmstudio:MODEL`, or `local:MODEL` for any OpenAI-compatible server at `PARAGLIDE_BASE_URL`.

**Other settings** are in the window's Settings (the gear), or in `.env` / the environment:
`PARAGLIDE_SPEAK=1` speaks answers aloud (the mic ignores it while it talks);
`PARAGLIDE_LANGUAGE=hi` (or `es`, `fr`, `auto`, ...) sets the language you speak;
`PARAGLIDE_PUSH_TO_TALK=1` only listens while you hold Ctrl+Space on Linux (GNOME asks you to
approve the shortcut once, and you can change it in its keyboard settings) or Right Ctrl on
Windows. The mic is always on otherwise. Settings can also make risky steps go ahead after a
countdown unless you skip them; by default they wait for your Allow.
Set a spending limit on the key at OpenRouter: Paraglide makes about one small model call per
request, and screen tasks send screenshots.

## Build from source (Linux, GNOME on Wayland)

Needs Rust, PipeWire, WebKitGTK 4.1, a Vulkan GPU driver (for local speech-to-text), and an
[OpenRouter](https://openrouter.ai) key.

```sh
git clone https://github.com/priyanshusaini105/paraglide && cd Paraglide
cp .env.example .env                      # then fill in OPENROUTER_API_KEY
curl -L -o models/ggml-small.bin https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin
cargo run --release -- ui                 # the window, dry-run: shows what it would do
cargo run --release -- ui --live          # really clicks and types
```

`run` instead of `ui` gives the same thing in the terminal. No GPU? Build with
`--no-default-features` (speech-to-text is then about 2.5 s instead of 0.13 s).

The first run asks GNOME for permission to share the screen and control input. After that:

- **Just speak.** The mic is always on. In "open brave **and** search for cats", the first part
  runs while you're still speaking, and the rest runs 300 ms after you stop. If you pause
  mid-sentence ("search for..."), it waits for the rest. You can also type.
- **Talk at full speed.** Say the next thing while the last one runs: it is understood right
  away and runs as soon as its turn comes. "Stop" stops what's running, and a correction
  ("open Firefox... no wait, Brave") replaces it.
- **Say it your way.** A fast model reads what you said ("search on google for deepseek",
  "open a new tab and go to youtube", "a little bit more") and turns it into actions; it starts
  while you're still talking. Anything that needs the screen ("click the first result", "find the
  cheapest flight to Mumbai") goes to the screenshot agent.
- **Risky steps ask first.** Sending, deleting, paying and similar steps wait for your "yes" (or the Yes button).
- **You take over:** move the mouse yourself and a live run stops (on Windows, Esc twice too). A
  screen corner always stops it.

## How it works

<p align="center"><img src="assets/architecture.svg" width="900" alt="Architecture: speech is detected and transcribed on your machine, one fast model call turns it into commands, which run instantly, replay a learned sequence, or go to a screen agent; a check scores each request and feeds what worked back"></p>

1. **Hear.** Voice detection and Whisper run on your machine, so audio never leaves it.
2. **Understand.** Short commands ("scroll down", "next tab", "zoom in", "again", "type hello",
   "open Spotify") run instantly with no model at all. Anything else takes one fast model call
   that turns what you said into commands; it starts on partial transcripts while you're still
   talking.
3. **Act.** Simple commands run at once. Anything that needs the screen goes to a screenshot
   agent that looks, acts and repeats until it's done. Risky steps wait for your OK.
4. **Learn.** Every live request is checked and scored, so what worked is reused next time.

While it acts, the app window minimizes itself so it doesn't cover what it's working on. A dark
dock at the top of the screen shows what it hears, what it's doing, and a task count with a timer,
and Paraglide's own orange pointer glides to each spot, with a label naming the target, just before
it clicks. Neither takes focus and clicks go through both. (On GNOME it runs through XWayland: Wayland
doesn't let a window keep itself on top.)

## It learns from every session

Each live request gets a score: +1 when it finishes, -1 when it loops, hits a limit or errors,
and -0.5 when you interrupt it. Repeating a request within 15 s marks the last try as failed.
"That's wrong" and "good job" let you score it yourself. After a `done`, a second model
(Jev) checks the screen in the background, and a doubtful `done` stops counting as a success.

- **Accuracy:** for similar requests, the model sees the steps that worked and the ones that failed.
- **Speed:** a request that worked before (with no clicks by position) is replayed without
  calling any model.
- `cargo run --release -- stats` shows success rate, speed and replays per session.

## What it records

Paraglide logs every request so it can be measured and improved. **The logs stay on your machine.**
`~/.local/state/paraglide/logs/<session>/` (on Windows `%LOCALAPPDATA%\paraglide\logs\<session>\`) holds three things: `events.jsonl` (what you said, the
model's replies, every action and timing), the audio of each request, and the screenshots sent to
the model. `memory.jsonl` next to it holds the scored requests. Delete either at any time.

Screenshots and your request **are** sent to the model provider you configure (OpenRouter by
default). Speech-to-text runs locally. See [SECURITY.md](SECURITY.md) for the safety model, and
for how to report a problem.

## Project layout

```
src/            the app
  main.rs         command line: ui, run, stats and the benchmarks
  run.rs          the agent: listen, understand, act, check, learn
  understand.rs   what you said -> commands (one fast model call)
  stt.rs          local speech-to-text (Whisper on the GPU)
  desktop.rs      what every platform shares: frames, key names, where local data lives
  portal.rs       screen capture and input on Linux (xdg-desktop-portal + PipeWire)
  windows.rs      screen capture, input and microphone on Windows (preview)
  llm.rs          model providers (OpenRouter, Groq, Cerebras, Gemini, Jev)
  memory.rs       scored past requests: hints and replay
  verify.rs       did it really finish? (Jev checks the screen)
  ui.rs, ui.html  the app window (a web view)
  bench/          click accuracy, end-to-end latency, routing benchmarks
bench/          benchmark data and results (RESULTS.md)
scripts/        recording and dataset helpers
assets/         logo and screenshots
site/           the website (GitHub Pages)
```

Not in git: `models/` (Whisper weights), `data/` (benchmark screenshots), `out/`, `.env`.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.

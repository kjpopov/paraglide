# Changelog

## v0.2.0

**Faster, without a model**
- Instant commands: scrolling ("scroll down a bit", "a little more"), tabs, zoom, back and forward,
  reload, copy, paste, undo, select all, media keys, `press ctrl shift t`, `type …`, `google …` and
  `open …`. They run in about a millisecond with no model call.

**Does more**
- Double-click, right-click, drag and wait.
- Guide mode: "show me how to …" points at the right place and explains it, and never clicks.
- Spoken answers (Linux: spd-say or espeak-ng; Windows: built in), and any language Whisper knows.
- Local models (Ollama, LM Studio, any OpenAI-compatible server) and Anthropic.

**Looks and feels like an assistant**
- Paraglide's own pointer glides to what it's about to click, and shows what it's doing: looking,
  waiting for your OK, done, or stopped.
- A floating dark dock at the top of the screen, with Allow and Skip for risky steps.

**You stay in control**
- You take over: moving the mouse stops a live run. A screen corner works too, and on Windows,
  Esc twice.
- Push to talk, as an option: hold Ctrl+Space (Linux) or Right Ctrl (Windows). Always-on is still
  the default.
- Risky steps can go ahead after a countdown unless you skip them, as an option. By default they
  wait for your Allow.

**Easier to set up**
- One-line installers: `curl -fsSL https://priyanshusaini105.github.io/paraglide/install.sh | sh`
  (Linux) and `irm https://priyanshusaini105.github.io/paraglide/install.ps1 | iex` (Windows).
- Settings and first run: paste your API keys (OpenRouter, Groq, Gemini, Cerebras, OpenAI,
  Anthropic) into the window; they're kept in your system keyring, never in a file. Pick dry run
  or live, language, spoken answers.
- `paraglide doctor` checks the setup (including whether your key is over its spending limit) and
  says how to fix what's missing.

**Fixes**
- Groq's gpt-oss models work (they can't switch thinking off; Paraglide asks for "low").
- Paraglide works when started from another folder or a shortcut.

## v0.1.2

- First Windows build (preview), alongside Linux.

## v0.1.0

- First release: voice in, actions on screen, on GNOME (Wayland).

# Contributing

Thanks for helping. Paraglide is early, and every choice so far is backed by a measurement in
`bench/RESULTS.md`. The project layout is in the README.

## Build and test

```sh
cargo test --release                       # unit tests (add --no-default-features without a Vulkan GPU)
cargo run --release -- ui                  # the window, dry-run: shows what it would do
```

Linux build needs: `pkg-config clang cmake` and the PipeWire, GTK 3 and WebKitGTK 4.1 development
packages (see `.github/workflows/ci.yml` for the exact Ubuntu list).

## Where things are

```
src/
  main.rs         subcommands
  agent/          understands a request and acts on the screen
    mod.rs          the session loop: hear, understand, act, check, log
    understand.rs   request -> commands (one fast model call)
    instant.rs      phrases that need no model ("scroll down", "next tab")
    commands.rs     the command lines and the risk check
    prompts.rs      what the screen agent is told
    memory.rs       learned replays
    verify.rs       "did it work?"
  voice/          mic, voice activity, spoken replies; stt.rs is Whisper
  platform/       screen, mouse and keys: linux.rs (portal), windows.rs
  app/            the window (ui.html), pointer (cursor.html), settings, doctor
  llm.rs          model providers
  bench/          the measurements behind bench/RESULTS.md
```

## Ground rules

- **Never commit** `.env`, API keys, voice recordings, screenshots, session logs or
  `memory.jsonl`. They live under `~/.local/state/paraglide/` on purpose. Test data with real
  people's names, messages or screens doesn't belong in the repo either.
- **Measure speed changes.** Speed is the point: say how a change affects time to first action
  (`run` prints it, and the session log records it).
- **Safety changes need a test.** Anything touching the risk check, confirmation or kill switch.
- The window is `src/app/ui.html` (plain HTML, CSS and JS in a web view, driven by the session
  log events in `src/app/mod.rs`).
- Keep it small: the shortest change that works, with one check that fails if it breaks.

By contributing you agree your work is licensed under MIT OR Apache-2.0, like the rest of the project.

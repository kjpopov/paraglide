# Contributing

Thanks for helping. Paraglide is early: the proof of concept in `poc/` exists to measure what
works before the real app is built (the plan is in `docs/superpowers/specs/`).

## Build and test

```sh
cd poc
cargo test --release                       # unit tests (add --no-default-features without a Vulkan GPU)
cargo run --release -- ui                  # the window, dry-run: shows what it would do
```

Linux build needs: `pkg-config clang cmake` and the PipeWire, GTK 3 and WebKitGTK 4.1 development
packages (see `.github/workflows/ci.yml` for the exact Ubuntu list).

## Ground rules

- **Never commit** `.env`, API keys, voice recordings, screenshots, session logs or
  `memory.jsonl`. They live under `~/.local/state/paraglide/` on purpose. Test data with real
  people's names, messages or screens doesn't belong in the repo either.
- **Measure speed changes.** Speed is the point: say how a change affects time to first action
  (`run` prints it, and the session log records it).
- **Safety changes need a test.** Anything touching the risk check, confirmation or kill switch.
- The window is `poc/src/ui.html` (plain HTML, CSS and JS in a web view, driven by the session
  log events in `ui.rs`). Check it in light and dark.
- Keep it small: the shortest change that works, with one check that fails if it breaks.

By contributing you agree your work is licensed under MIT OR Apache-2.0, like the rest of the project.

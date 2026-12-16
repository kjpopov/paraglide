# Phase 1 results

Machine: Arch Linux, GNOME 50.5 on Wayland, one 1920×1080 display at 100% scale, Ryzen 5 5600H, RTX 2050 4 GB.

## Question 1: can Rust see and click on GNOME Wayland? Yes.

Route: one combined RemoteDesktop + ScreenCast portal session (`ashpd` 0.14), frames over PipeWire (`pipewire` 0.10, shared memory, BGRx), input through the portal. Code: `src/portal.rs`, run with `cargo run --release -- portal`.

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

Still to check: clicks and keyboard input (covered by `poc run`), the GlobalShortcuts Stop key, fractional scaling (needs `scale-monitor-framebuffer` turned on in GNOME), multi-monitor.

## Question 2: which fast model clicks accurately?

_Pending._

## Question 3: where does the time go?

_Pending._

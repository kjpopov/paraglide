#!/usr/bin/env bash
# Record all 10 voice commands in ONE take with the mic already open (the Phase 2
# always-open-mic design), then split it into bench/voice/cmdNN.wav automatically.
# Usage: scripts/record_take.sh [pipewire-source]   (default: your default mic)
#   e.g. scripts/record_take.sh alsa_input.pci-0000_04_00.6.analog-stereo   (laptop mic)
# Works without a keyboard: phrases appear on a timer. Say each one once, naturally,
# then stay quiet until the next one appears.
set -euo pipefail
cd "$(dirname "$0")/.."
phrases=(
  "open firefox"
  "scroll down"
  "press enter"
  "go back"
  "type hello world"
  "click the search box"
  "search for weather tomorrow"
  "open a new tab and go to github dot com"
  "find the downloads folder"
  "close this tab"
)
mkdir -p bench/voice/old
mv bench/voice/cmd*.wav bench/voice/old/ 2>/dev/null || true
: > bench/voice/transcripts.tsv
for i in "${!phrases[@]}"; do printf "cmd%02d.wav\t%s\n" "$((i + 1))" "${phrases[$i]}" >> bench/voice/transcripts.tsv; done

src=${1:-$(pactl get-default-source)}
echo "Mic: $src"
pw-record --target "$src" --rate 16000 --channels 1 --format s16 bench/voice/take.wav &
rec=$!
trap 'kill -INT $rec 2>/dev/null || true' EXIT
echo "Mic is open. Stay quiet for 3 seconds..."
sleep 3
for i in "${!phrases[@]}"; do
  echo
  echo "  [$((i + 1))/10]  SAY:  \"${phrases[$i]}\""
  sleep $(( ${#phrases[$i]} > 20 ? 5 : 4 ))
  echo "          (quiet)"
  sleep 2
done
kill -INT "$rec"; wait "$rec" 2>/dev/null || true; trap - EXIT
echo
cargo run -q --release -- split bench/voice/take.wav

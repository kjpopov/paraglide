#!/usr/bin/env bash
# Record the Phase 1 voice commands (16 kHz mono WAV) into poc/voice/.
# For each phrase: press Enter, say it naturally, press Enter again to stop.
# Leave about half a second of silence after you finish speaking: the test
# measures how fast the end of speech is detected.
set -euo pipefail
cd "$(dirname "$0")/../voice"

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

: > transcripts.tsv
echo "Mic: $(pactl get-default-source 2>/dev/null || echo default)"
for i in "${!phrases[@]}"; do
  n=$(printf "%02d" "$((i + 1))")
  p="${phrases[$i]}"
  echo
  echo "[$n] Say: \"$p\"   (Enter to start)"
  read -r
  pw-record --rate 16000 --channels 1 --format s16 "cmd$n.wav" &
  rec=$!
  echo "    recording... Enter to stop"
  read -r
  kill -INT "$rec"
  wait "$rec" 2>/dev/null || true
  printf "cmd%s.wav\t%s\n" "$n" "$p" >> transcripts.tsv
done
echo
echo "Saved $(ls cmd*.wav | wc -l) recordings and transcripts.tsv in poc/voice/"

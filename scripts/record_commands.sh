#!/usr/bin/env bash
# Record the Phase 1 voice commands (16 kHz mono WAV) into bench/voice/.
# In a terminal: press Enter, say it naturally, press Enter again to stop.
# Without a keyboard (Claude Code's !): a 3-2-1 countdown, then a fixed 3-5 s take.
# Leave about half a second of silence after you finish speaking: the test
# measures how fast the end of speech is detected.
set -euo pipefail
cd "$(dirname "$0")/../bench/voice"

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
  if [ -t 0 ]; then
    echo "[$n] Say: \"$p\"   (Enter to start)"
    read -r
    pw-record --rate 16000 --channels 1 --format s16 "cmd$n.wav" &
    rec=$!
    echo "    recording... Enter to stop"
    read -r
    kill -INT "$rec"
    wait "$rec" 2>/dev/null || true
  else
    # No keyboard (e.g. run through Claude Code's !): fixed-length takes.
    secs=$(( ${#p} > 20 ? 5 : 3 ))
    echo "[$n] Next: \"$p\"" >&2
    for c in 3 2 1; do echo "    $c..." >&2; sleep 1; done
    echo "    SPEAK NOW ($secs s)" >&2
    timeout -s INT "$secs" pw-record --rate 16000 --channels 1 --format s16 "cmd$n.wav" || true
  fi
  printf "cmd%s.wav\t%s\n" "$n" "$p" >> transcripts.tsv
done
echo
echo "Saved $(ls cmd*.wav | wc -l) recordings and transcripts.tsv in bench/voice/"

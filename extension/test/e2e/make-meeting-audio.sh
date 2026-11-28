#!/usr/bin/env bash
# A three-person meeting from local TTS, as two files on one timeline:
#   OUT_DIR/mic.wav  - my microphone: piper en_US-ryan-high, with light room noise (48 kHz mono,
#                      played into the private test audio server's microphone)
#   OUT_DIR/tab.wav  - the meeting tab: two remote voices taking turns, piper en_US-amy-medium
#                      ("Dana") and piper en_US-ryan-high ("Lee"), some answering within 0.25 s
#                      (48 kHz mono, played by the meeting page)
#   OUT_DIR/script.tsv - start second, who, line
# Nobody is recorded: every voice is synthesized.
set -euo pipefail
out=${1:?usage: make-meeting-audio.sh OUT_DIR}
mkdir -p "$out"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
voice=${PIPER_VOICE:-$HOME/.local/share/piper-voices/en_US-ryan-high.onnx}
piper=${PIPER:-$HOME/.local/bin/piper}

voices=$(dirname "$voice")
dana_voice=${DANA_VOICE:-$voices/en_US-amy-medium.onnx}
lee_voice=${LEE_VOICE:-$voices/en_US-ryan-high.onnx}
for v in "$voice" "$dana_voice" "$lee_voice"; do
  # Diarization hears two espeak voices, or two male piper voices, as one person; a female and a
  # male piper voice (amy, ryan) it tells apart. Lee shares ryan with me, on the other channel.
  [ -f "$v" ] || { echo "missing piper voice $v (from huggingface.co/rhasspy/piper-voices)" >&2; exit 1; }
done

say() { # say <n> <who> <text>
  local model
  case "$2" in
    me) model=$voice ;;
    dana) model=$dana_voice ;;
    lee) model=$lee_voice ;;
  esac
  echo "$3" | "$piper" -m "$model" -f "$work/$1.raw.wav" >/dev/null 2>&1
  sox "$work/$1.raw.wav" -r 48000 -c 1 -b 16 "$work/$1.wav" norm -3
}

# who|gap after the previous line (s)|text
lines=(
  "me|1.0|Good morning everyone. Thanks for joining the quarterly planning call. Let's start with the marketing budget."
  "dana|1.0|Sure. The marketing budget for next quarter is forty two thousand dollars, mostly for the trade show in Denver."
  "lee|0.25|I can confirm that. The booth in Denver is already reserved for the second week of March."
  "me|1.0|That sounds reasonable. Can you send the spreadsheet to the whole team by Friday afternoon?"
  "dana|1.0|Yes. I will email the spreadsheet tomorrow morning, and I will copy the finance department."
  "lee|0.25|And I will book the flights to Denver before the end of the month."
  "dana|0.3|Lee, can you also check the hotel prices near the convention center?"
  "lee|0.25|Sure. I already have three quotes, and the cheapest one is two blocks away."
  "me|1.0|Perfect. Let's meet again next Tuesday to review the numbers. Thank you."
  "dana|1.0|Thanks everyone, talk to you on Tuesday."
)

sox -n -r 48000 -c 1 -b 16 "$work/lead.wav" trim 0 1.5
mic=("$work/lead.wav"); tab=("$work/lead.wav")
t=1.5
: > "$out/script.tsv"
i=0
for entry in "${lines[@]}"; do
  i=$((i + 1))
  IFS='|' read -r who gap text <<< "$entry"
  if [ "$i" -gt 1 ]; then
    sox -n -r 48000 -c 1 -b 16 "$work/gap$i.wav" trim 0 "$gap"
    mic+=("$work/gap$i.wav"); tab+=("$work/gap$i.wav")
    t=$(echo "$t + $gap" | bc -l)
  fi
  say "$i" "$who" "$text"
  len=$(soxi -D "$work/$i.wav")
  sox -n -r 48000 -c 1 -b 16 "$work/hush$i.wav" trim 0 "$len"
  printf '%s\t%s\t%s\n' "$t" "$who" "$text" >> "$out/script.tsv"
  if [ "$who" = me ]; then mic+=("$work/$i.wav"); tab+=("$work/hush$i.wav"); else mic+=("$work/hush$i.wav"); tab+=("$work/$i.wav"); fi
  t=$(echo "$t + $len" | bc -l)
done
mic+=("$work/lead.wav"); tab+=("$work/lead.wav")
sox "${mic[@]}" "$work/mic-clean.wav"
sox "${tab[@]}" "$out/tab.wav"
sox -n -r 48000 -c 1 -b 16 "$work/noise.wav" synth "$(soxi -D "$work/mic-clean.wav")" pinknoise vol 0.012
sox -m "$work/mic-clean.wav" "$work/noise.wav" -b 16 "$out/mic.wav"
soxi -D "$out/mic.wav"

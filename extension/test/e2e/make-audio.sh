#!/usr/bin/env bash
# Two clearly different voices taking turns (piper en_US-ryan-high and espeak female), with a
# little room noise under everything, as one mono 48 kHz WAV for Chrome's fake microphone.
# With --stereo: left = the first voice only (the microphone, "me"), right = the second voice
# only (the meeting tab), 16 kHz, as a meeting capture is.
set -euo pipefail
out=${1:?usage: make-audio.sh OUT.wav [--stereo]}
stereo=${2:-}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
voice=${PIPER_VOICE:-$HOME/.local/share/piper-voices/en_US-ryan-high.onnx}
piper=${PIPER:-$HOME/.local/bin/piper}

ryan() { echo "$2" | "$piper" -m "$voice" -f "$work/$1.raw.wav" >/dev/null 2>&1; sox "$work/$1.raw.wav" -r 48000 -c 1 -b 16 "$work/$1.wav" norm -3; }
other() { espeak -v en-us+f3 -s 150 -w "$work/$1.raw.wav" "$2"; sox "$work/$1.raw.wav" -r 48000 -c 1 -b 16 "$work/$1.wav" norm -3; }

ryan 1 "Good morning everyone. Thanks for joining the quarterly planning call. Let's start with the marketing budget."
other 2 "Sure. The marketing budget for next quarter is forty two thousand dollars, mostly for the trade show in Denver."
ryan 3 "That sounds reasonable. Can you send the spreadsheet to the whole team by Friday afternoon?"
other 4 "Yes. I will email the spreadsheet tomorrow morning, and I will copy the finance department."
ryan 5 "Perfect. Let's meet again next Tuesday to review the numbers. Thank you."

sox -n -r 48000 -c 1 -b 16 "$work/gap.wav" trim 0 0.9
sox -n -r 48000 -c 1 -b 16 "$work/lead.wav" trim 0 1.5
sox "$work/lead.wav" "$work/1.wav" "$work/gap.wav" "$work/2.wav" "$work/gap.wav" "$work/3.wav" "$work/gap.wav" "$work/4.wav" "$work/gap.wav" "$work/5.wav" "$work/lead.wav" "$work/speech.wav"
len=$(soxi -D "$work/speech.wav")
sox -n -r 48000 -c 1 -b 16 "$work/noise.wav" synth "$len" pinknoise vol 0.012
if [ "$stereo" = "--stereo" ]; then
  hush() { sox -n -r 48000 -c 1 -b 16 "$work/hush$1.wav" trim 0 "$(soxi -D "$work/$1.wav")"; }
  for i in 1 2 3 4 5; do hush $i; done
  sox "$work/lead.wav" "$work/1.wav" "$work/gap.wav" "$work/hush2.wav" "$work/gap.wav" "$work/3.wav" "$work/gap.wav" "$work/hush4.wav" "$work/gap.wav" "$work/5.wav" "$work/lead.wav" "$work/me.wav"
  sox "$work/lead.wav" "$work/hush1.wav" "$work/gap.wav" "$work/2.wav" "$work/gap.wav" "$work/hush3.wav" "$work/gap.wav" "$work/4.wav" "$work/gap.wav" "$work/hush5.wav" "$work/lead.wav" "$work/them.wav"
  sox -m "$work/me.wav" "$work/noise.wav" "$work/me-noisy.wav"
  sox -M "$work/me-noisy.wav" "$work/them.wav" -r 16000 -b 16 "$out"
else
  sox -m "$work/speech.wav" "$work/noise.wav" -b 16 "$out"
fi
soxi -D "$out"

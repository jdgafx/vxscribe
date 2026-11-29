#!/usr/bin/env bash
# A rambling "think out loud" monologue from local TTS (piper en_US-ryan-high), about 2.5 minutes:
# repeats, a change of mind, one decision, two to-dos, two coding tasks in named projects and one
# open question, with pauses between thoughts.
#   OUT_DIR/think.wav   48 kHz mono, played into the private test audio server's microphone
#   OUT_DIR/think.txt   the script, one thought per line
# Nobody is recorded: the voice is synthesized.
set -euo pipefail
out=${1:?usage: make-think-audio.sh OUT_DIR}
mkdir -p "$out"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
voice=${PIPER_VOICE:-$HOME/.local/share/piper-voices/en_US-ryan-high.onnx}
piper=${PIPER:-$HOME/.local/bin/piper}
[ -f "$voice" ] || { echo "missing piper voice $voice (from huggingface.co/rhasspy/piper-voices)" >&2; exit 1; }

# gap before the thought (s)|text
thoughts=(
  "0.5|Okay. So, um, I just want to think through a few things out loud, because I keep forgetting them."
  "1.5|First thing, the photo backups. I keep, I keep losing track of where the photo backups actually go. There's the external drive, and there's the cloud folder, and I never know which one is current."
  "2.5|Anyway. Second thing. The VX Scribe phone app. I really want to be able to record on my phone when I'm out walking. Coding from anywhere. That's the whole point, coding from anywhere."
  "2.0|So I was thinking maybe a native Android app. But honestly, no. A web app is simpler. Okay, I've decided. We're going with the installable web app, not the native Android app. That's the decision."
  "3.0|Oh, and I need to call the dentist on Monday to move my appointment. Don't let me forget that. Call the dentist on Monday."
  "2.5|Back to the photo backups. Yeah, the real problem is that the external drive is the only real copy, because the cloud folder stopped syncing back in October, I think. So that's a risk."
  "2.0|And I should buy a second external drive this week, so there are two copies."
  "3.0|Okay, coding stuff. In the vxscribe repo, I need to add a share target, so voice memos from other apps can go straight into the pipeline. That's for vxscribe."
  "2.0|And also, uh, in the goldengoose project, fix the login redirect bug. The one where it loops back to the sign in page every time."
  "3.0|And then, hmm. I'm not sure whether the phone recording keeps going when the screen turns off. I really don't know. I should test that."
  "2.5|So anyway, the phone app. Yeah. The web app approach, that's what we're doing. Installable, works offline, and it syncs when the laptop is back. Coding from anywhere."
  "2.0|Okay. I think that's everything for now."
)
: > "$out/think.txt"
parts=()
i=0
for t in "${thoughts[@]}"; do
  gap=${t%%|*}; text=${t#*|}
  echo "$text" >> "$out/think.txt"
  sox -n -r 48000 -c 1 -b 16 "$work/gap$i.wav" trim 0 "$gap"
  echo "$text" | "$piper" -m "$voice" --length_scale 1.08 -f "$work/raw$i.wav" >/dev/null 2>&1
  sox "$work/raw$i.wav" -r 48000 -c 1 -b 16 "$work/t$i.wav" norm -3
  parts+=("$work/gap$i.wav" "$work/t$i.wav")
  i=$((i + 1))
done
sox -n -r 48000 -c 1 -b 16 "$work/tail.wav" trim 0 2
sox "${parts[@]}" "$work/tail.wav" "$work/think.wav"
# Light room noise, as a real microphone has.
sox -n -r 48000 -c 1 -b 16 "$work/noise.wav" synth "$(soxi -D "$work/think.wav")" pinknoise vol 0.004
sox -m "$work/think.wav" "$work/noise.wav" "$out/think.wav"
echo "wrote $out/think.wav ($(soxi -d "$out/think.wav"))"

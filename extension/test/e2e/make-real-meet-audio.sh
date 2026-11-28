#!/usr/bin/env bash
# A three-voice planning meeting for the real Google Meet test (real-meet.mjs), one track per
# participant on a shared timeline (silence while the others talk), so each voice can be played
# into its own private microphone:
#   OUT_DIR/me.wav, dana.wav, lee.wav   48 kHz mono, equal length
#   OUT_DIR/script.tsv                  start second, who, line
# Voices: me = piper en_GB-alan-medium, Dana = en_US-amy-medium, Lee = en_US-ryan-high.
# Nobody is recorded: every voice is synthesized.
set -euo pipefail
out=${1:?usage: make-real-meet-audio.sh OUT_DIR}
mkdir -p "$out"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
voices=${PIPER_VOICES:-$HOME/.local/share/piper-voices}
piper=${PIPER:-$HOME/.local/bin/piper}
declare -A model=([me]=en_GB-alan-medium [dana]=en_US-amy-medium [lee]=en_US-ryan-high)

lines=(
  "me|1.0|Hi Dana, hi Lee. Thanks for jumping on. Let's decide the launch plan for the VX Scribe phone app."
  "dana|1.2|Sure. I tested the installable web app on my phone yesterday. Recording worked offline, and it uploaded as soon as I was back on wifi."
  "lee|1.0|Good. On my side, the share target works for voice memos from the Samsung recorder app."
  "me|1.2|Great. So here is the decision. We ship the web app to the beta group on Monday."
  "dana|0.8|Agreed, Monday it is. I'll write the install guide for the beta testers by Friday."
  "lee|1.0|And I'll fix the bug where the upload button stays disabled after a failed upload. That one is in the vxscribe repo."
  "me|1.2|One open question. Does recording keep going with the screen off on Android? Lee, can you test that on a Galaxy phone?"
  "lee|0.8|Yes. I'll test it on the Galaxy A36 tomorrow morning."
  "dana|1.0|Also, the budget for the beta is twelve hundred dollars, mostly speech to text credits."
  "me|1.0|That works. Dana, can you also send the beta invite email on Monday morning?"
  "dana|0.8|Will do, I'll send it at nine."
  "lee|1.2|One risk, though. If the laptop is asleep for a long time, recordings pile up on the phone. We should show how many are waiting."
  "me|1.0|Good point. Lee, please add a waiting count to the phone screen, also in the vxscribe repo."
  "dana|1.0|And the release notes should explain that the transcript and write-up arrive once the laptop is back online."
  "lee|1.2|Last thing from me. We should keep the desktop extension and the phone app on the same release number."
  "me|1.0|Agreed. Okay, to recap. We ship Monday. Dana writes the install guide by Friday and sends the invite Monday at nine. Lee fixes the upload button bug and tests screen off recording. Thanks, everyone."
)
t=0
: > "$out/script.tsv"
for who in me dana lee; do : > "$work/$who.list"; done
n=0
for l in "${lines[@]}"; do
  IFS='|' read -r who gap text <<< "$l"
  t=$(python3 -c "print(round($t + $gap, 3))")
  echo "$text" | "$piper" -m "$voices/${model[$who]}.onnx" -f "$work/raw$n.wav" >/dev/null 2>&1
  sox "$work/raw$n.wav" -r 48000 -c 1 -b 16 "$work/l$n.wav" norm -3
  dur=$(soxi -D "$work/l$n.wav")
  printf '%s\t%s\t%s\n' "$t" "$who" "$text" >> "$out/script.tsv"
  echo "$n $t" >> "$work/$who.list"
  t=$(python3 -c "print(round($t + $dur, 3))")
  n=$((n + 1))
done
total=$(python3 -c "print(round($t + 3, 3))")
for who in me dana lee; do
  sox -n -r 48000 -c 1 -b 16 "$work/$who.base.wav" trim 0 "$total"
  args=("$work/$who.base.wav")
  while read -r i at; do
    sox "$work/l$i.wav" "$work/$who.p$i.wav" pad "$at"
    args+=("$work/$who.p$i.wav")
  done < "$work/$who.list"
  if [ ${#args[@]} -gt 1 ]; then sox -m "${args[@]}" "$work/$who.mix.wav"; else cp "$work/$who.base.wav" "$work/$who.mix.wav"; fi
  # sox -m scales every input down; one voice speaks at a time per track, so normalize back.
  if [ ${#args[@]} -gt 1 ]; then sox "$work/$who.mix.wav" "$out/$who.wav" trim 0 "$total" norm -3; else sox "$work/$who.mix.wav" "$out/$who.wav" trim 0 "$total"; fi
done
echo "wrote $out/{me,dana,lee}.wav (${total} s) and script.tsv"

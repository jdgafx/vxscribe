#!/usr/bin/env bash
# Desktop recording path (what vxscribe.service does on a detected call): SIGKILL the daemon mid-recording, restart
# it, and check the recording comes back: decodes, about as long as what was recorded, mic left + speakers right,
# queued, then transcribed with both voices. Isolation as user-checks/vxscribe/run.sh: private PipeWire (two null
# sinks only), separate daemon instance on its own port with private HOME/XDG dirs. Usage: desktop-kill.sh BIN
set -uo pipefail
BIN=${1:?usage: desktop-kill.sh BIN}
FIX=${VX_FIXTURES:-/home/chris2/dev/user-checks/vxscribe/fixtures}  # speaker_a.wav (mic) and speaker_b.wav (speakers)
RUN="$(mktemp -d "$XDG_RUNTIME_DIR/vxf.XXXXXX")"; chmod 700 "$RUN"
mkdir -p "$RUN/pwcfg" "$RUN/home" "$RUN/xdg/config/universal-vxscribe" "$RUN/xdg/data" "$RUN/xdg/state"
PIDS=(); FAILS=0
log() { printf '[desk] %s\n' "$*"; }
ok() { log "PASS $*"; }
bad() { log "FAIL $*"; FAILS=$((FAILS+1)); }
cleanup() { for p in "${PIDS[@]}"; do kill -TERM -- "-$p" 2>/dev/null; done; sleep 1; for p in "${PIDS[@]}"; do kill -KILL -- "-$p" 2>/dev/null; done; log "artifacts: $RUN; failures: $FAILS"; }
trap cleanup EXIT
start_bg() { local name=$1; shift
  setsid bash -c 'echo $$ > "$1"; shift; exec "$@"' _ "$RUN/$name.pid" \
    env -i PATH="$PATH" HOME="$RUN/home" XDG_RUNTIME_DIR="$RUN" XDG_CONFIG_HOME="$RUN/pwcfg" XDG_STATE_HOME="$RUN/xdg/state" XDG_DATA_HOME="$RUN/xdg/data" "$@" \
    > "$RUN/$name.log" 2>&1 < /dev/null &
  for _ in $(seq 50); do [ -s "$RUN/$name.pid" ] && break; sleep 0.1; done; PIDS+=("$(cat "$RUN/$name.pid")"); }
start_bg pw pipewire; for _ in $(seq 50); do [ -S "$RUN/pipewire-0" ] && break; sleep 0.1; done
start_bg pp pipewire-pulse; PSOCK="$RUN/pulse/native"; for _ in $(seq 50); do [ -S "$PSOCK" ] && break; sleep 0.1; done
PA() { env PULSE_SERVER="unix:$PSOCK" pactl "$@"; }
PA load-module module-null-sink sink_name=vxmic sink_properties=device.description=vxmic >/dev/null
PA load-module module-null-sink sink_name=vxspk sink_properties=device.description=vxspk >/dev/null
start_bg wp wireplumber -p policy; sleep 1.5
PA set-default-sink vxspk; PA set-default-source vxmic.monitor; sleep 0.5
[ "$(PA list short sources | cut -f2 | sort | tr '\n' ' ')" = "vxmic.monitor vxspk.monitor " ] || { bad "private audio server not isolated"; exit 1; }
PORT="$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1])')"
CFG="$RUN/xdg/config/universal-vxscribe"
cat > "$CFG/config.json" <<JSON
{"bind_addr":"127.0.0.1:$PORT","external_base_url":null,"default_stt_vendor":"deepgram","default_stt_model":"nova-3",
 "default_llm_vendor":"open_router","default_llm_model":"openai/gpt-4.1-mini","default_audio_format":"ogg_opus",
 "sample_rate":16000,"auto_detect_meetings":false,"auto_detect_speakerphone":true,"default_profile":"personal",
 "work_domains":[],"android_apk_path":null,"host_name":null}
JSON
DATA="$RUN/xdg/data/universal-vxscribe"
serve() {  # the key is passed only as an inherited env var, never on a command line
  setsid bash -c 'echo $$ > "$1"; shift; exec "$@"' _ "$RUN/vx$1.pid" \
    env -i PATH="$PATH" HOME="$RUN/home" XDG_CONFIG_HOME="$RUN/xdg/config" XDG_DATA_HOME="$RUN/xdg/data" XDG_STATE_HOME="$RUN/xdg/state" \
    PULSE_SERVER="unix:$PSOCK" RUST_LOG=info DEEPGRAM_API_KEY="$DEEPGRAM_API_KEY" "$BIN" serve --no-tray --bind "127.0.0.1:$PORT" > "$RUN/server$1.log" 2>&1 < /dev/null &
  for _ in $(seq 50); do [ -s "$RUN/vx$1.pid" ] && break; sleep 0.1; done; PIDS+=("$(cat "$RUN/vx$1.pid")")
  for _ in $(seq 100); do curl -s -o /dev/null "http://127.0.0.1:$PORT/" && return 0; sleep 0.2; done; return 1; }
[ -n "${DEEPGRAM_API_KEY:-}" ] || { bad "no DEEPGRAM_API_KEY in env"; exit 1; }
serve 1 || { bad "daemon 1 did not start"; exit 1; }
TOKEN="$(cat "$CFG/owner_token")"
api() { curl -s -H "Authorization: Bearer $TOKEN" "$@"; }
ID="$(api -X POST "http://127.0.0.1:$PORT/api/record/start" | python3 -c 'import json,sys;print(json.load(sys.stdin)["session_id"])')" || { bad "record start"; exit 1; }
T0=$(date +%s.%N); log "recording $ID"
env PULSE_SERVER="unix:$PSOCK" paplay --device=vxmic "$FIX/speaker_a.wav" & PA1=$!; env PULSE_SERVER="unix:$PSOCK" paplay --device=vxspk "$FIX/speaker_b.wav" & PA2=$!
sleep "${KILL_AFTER:-14}"
kill -KILL "$(cat "$RUN/vx1.pid")"; TK=$(date +%s.%N)
REC=$(python3 -c "print(round($TK-$T0,2))"); log "SIGKILL after ${REC}s of recording"
wait $PA1 $PA2
STAGED=$(ls -la "$DATA/recordings/" 2>/dev/null | grep -c 'pcm.partial'); log "staged files after kill: $(ls -a "$DATA/recordings/" | tr '\n' ' ')"
[ "$STAGED" -ge 1 ] && ok "a staged capture survived the kill" || bad "no staged capture after the kill"
serve 2 || { bad "daemon 2 did not start"; exit 1; }
grep -E "recovered|interrupted" "$RUN/server2.log" | sed 's/\x1b\[[0-9;]*m//g' | cut -c1-220
for _ in $(seq 120); do
  M="$(api "http://127.0.0.1:$PORT/api/meetings/$ID")"
  ST="$(echo "$M" | python3 -c 'import json,sys;print(json.load(sys.stdin).get("status",""))' 2>/dev/null)"
  case "$ST" in completed|done|failed|no_speech|summarizing|uploading) break;; esac; sleep 1; done
echo "$M" | python3 -c 'import json,sys;m=json.load(sys.stdin);print("[desk] meeting status=%s audio=%s duration_ms=%s error=%s"%(m.get("status"),m.get("audio_path"),m.get("duration_ms"),m.get("error_message")))'
AUD="$(echo "$M" | python3 -c 'import json,sys;print(json.load(sys.stdin).get("audio_path") or "")')"
if [ -f "$AUD" ]; then
  DUR=$(ffprobe -v error -show_entries format=duration -of csv=p=0 "$AUD"); CH=$(ffprobe -v error -show_entries stream=channels -of csv=p=0 "$AUD")
  python3 -c "import sys; d=float('$DUR'); sys.exit(0 if abs(d-$REC)<=1.5 else 1)" && ok "recovered file decodes: ${DUR}s of ${REC}s recorded, $CH channels" || bad "recovered duration ${DUR}s vs ${REC}s recorded"
  RMS=$(ffmpeg -v error -i "$AUD" -f s16le -ac 2 -ar 16000 - | python3 -c '
import sys,array,math; a=array.array("h",sys.stdin.buffer.read()); L=a[0::2]; R=a[1::2]
r=lambda x: math.sqrt(sum(v*v for v in x)/max(1,len(x)))/32768; print("%.4f %.4f"%(r(L),r(R)))')
  set -- $RMS; python3 -c "import sys; sys.exit(0 if $1>0.005 and $2>0.005 else 1)" && ok "mic left and speakers right both carry sound (rms L=$1 R=$2)" || bad "a channel is silent (rms L=$1 R=$2)"
else bad "no recovered audio file"; fi
echo "$M" | python3 -c '
import json,sys; m=json.load(sys.stdin); t=json.loads(m.get("transcript_json") or "null") if isinstance(m.get("transcript_json"),str) else m.get("transcript")
segs=(t or {}).get("segments",[]) if isinstance(t,dict) else []
for s in segs: print("[desk]   ch%s %s: %s"%(s.get("channel"),s.get("speaker_id"),s.get("text")))
low=" ".join(s.get("text","").lower() for s in segs)
need={"A (mic)":["budget","warehouse"],"B (speakers)":["contractor","roof"]}
miss=[k for v in need.values() for k in v if k not in low]
print("[desk] %s transcript of the recovered recording has %s" % ("PASS" if segs and not miss else "FAIL", "every key word before the kill" if not miss else "missing "+",".join(miss)))
sys.exit(0 if segs and not miss else 1)' || FAILS=$((FAILS+1))
exit $FAILS

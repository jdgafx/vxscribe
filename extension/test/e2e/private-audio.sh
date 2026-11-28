#!/usr/bin/env bash
# Run a command against a PRIVATE PipeWire + pipewire-pulse server (own XDG_RUNTIME_DIR and
# socket, WirePlumber in its policy-only profile, so no real device ever appears in it): null
# sink vxtest is its default output, and vxmicin (vxmic's monitor) its default microphone. Everything the command plays (Chromium's tab audio and its playback) goes into
# that null sink, never to this computer's speakers, and nothing is loaded into, or changed on,
# the real audio server. The private server is stopped on exit, even on Ctrl+C or kill.
#
#   test/e2e/private-audio.sh node test/e2e/meeting-browser.mjs
set -euo pipefail
RUN=$(mktemp -d "${TMPDIR:-/tmp}/vx-private-audio.XXXXXX")
chmod 700 "$RUN"
PIDS=()
cleanup() {
  set +e
  for p in "${PIDS[@]}"; do kill -TERM -- "-$p" 2>/dev/null || kill -TERM "$p" 2>/dev/null; done
  sleep 0.5
  for p in "${PIDS[@]}"; do kill -0 "$p" 2>/dev/null && kill -KILL -- "-$p" 2>/dev/null; done
  rm -rf -- "$RUN"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

start_bg() { # start_bg <name> <cmd...>: own session; the pid file holds the real pid
  local name=$1; shift
  setsid bash -c 'echo $$ > "$1"; shift; exec "$@"' _ "$RUN/$name.pid" \
    env -i PATH="$PATH" HOME="$RUN" XDG_RUNTIME_DIR="$RUN" XDG_CONFIG_HOME="$RUN/cfg" XDG_STATE_HOME="$RUN/state" XDG_DATA_HOME="$RUN/data" "$@" \
    > "$RUN/$name.log" 2>&1 < /dev/null &
  for _ in $(seq 50); do [ -s "$RUN/$name.pid" ] && break; sleep 0.1; done
  PIDS+=("$(cat "$RUN/$name.pid")")
}
mkdir -p "$RUN/cfg" "$RUN/state" "$RUN/data"
start_bg pw pipewire
for _ in $(seq 50); do [ -S "$RUN/pipewire-0" ] && break; sleep 0.1; done
[ -S "$RUN/pipewire-0" ] || { echo "private pipewire did not start: $(tail -3 "$RUN/pw.log")" >&2; exit 1; }
start_bg pp pipewire-pulse
SOCK="$RUN/pulse/native"
for _ in $(seq 50); do [ -S "$SOCK" ] && break; sleep 0.1; done
[ -S "$SOCK" ] || { echo "private pipewire-pulse did not start: $(tail -3 "$RUN/pp.log")" >&2; exit 1; }
PA() { env PULSE_SERVER="unix:$SOCK" pactl "$@"; }
PA info | grep -q "Server String: unix:$SOCK" || { echo "pactl is not talking to the private server" >&2; exit 1; }
PA load-module module-null-sink sink_name=vxtest sink_properties=device.description=vxtest > /dev/null
# A second null sink whose monitor is this server's default microphone: a test plays its
# "microphone" file into vxmic (paplay --device=vxmic) and the browser records it as its mic.
PA load-module module-null-sink sink_name=vxmic sink_properties=device.description=vxmic > /dev/null
# Chromium lists no monitor sources as microphones, so the mic is a plain source over vxmic.monitor.
PA load-module module-remap-source master=vxmic.monitor source_name=vxmicin source_properties=device.description=vxmicin > /dev/null
# WirePlumber's "policy" profile only: it links streams and keeps the default node, and never
# starts the hardware monitors, so no real device can appear in this server.
start_bg wp wireplumber -p policy
sleep 1.5
PA set-default-sink vxtest
PA set-default-source vxmicin
sleep 0.3
[ "$(PA get-default-sink)" = vxtest ] || { echo "private default sink is $(PA get-default-sink)" >&2; exit 1; }
[ "$(PA get-default-source)" = vxmicin ] || { echo "private default source is $(PA get-default-source)" >&2; exit 1; }
[ "$(PA list short sinks | cut -f2 | sort | tr '\n' ' ')" = "vxmic vxtest " ] || { echo "private server has unexpected sinks" >&2; exit 1; }
echo "[private-audio] private server up at unix:$SOCK (null sinks vxtest, vxmic; no devices)"
export PULSE_SERVER="unix:$SOCK" VX_PRIVATE_PULSE="unix:$SOCK"
"$@"

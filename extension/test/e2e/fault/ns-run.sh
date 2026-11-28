#!/usr/bin/env bash
# ns-run.sh netdrop|netstall|offlinestop|diskfull [WORK_ROOT] — run faults.mjs in a private user+mount+net namespace.
# offlinestop must stay offline through Stop: FAULT_AT=300 FAULT_FRAMES=1000 ./ns-run.sh offlinestop (the defaults restore the
# network at frame 180, before Stop, so the live transcript finishes and the case is not exercised).
# Inside: only loopback; api.deepgram.com -> 127.0.0.1 (bind-mounted hosts file); 127.0.0.1:443 is bridged over a
# unix socket to a socat outside that connects to the real api.deepgram.com:443 (TLS stays end to end).
# netdrop: the outside bridge is killed while the flag file net.off exists (live connection cut, reconnects refused).
# diskfull: the daemon's data dir is an 8 MB tmpfs; the fault fills it to 64 KB free, the restore frees it.
set -uo pipefail
D="$(cd "$(dirname "$0")" && pwd)"
S=$1
ROOT=${2:-$(mktemp -d)}
W="$ROOT/$S"; mkdir -p "$W"
SOCK="$XDG_RUNTIME_DIR/vxf-$S.sock"; rm -f "$SOCK"
BIN=${VXSCRIBE_BIN:-$(cd "$D/../../../.." && pwd)/target/debug/vxscribe}

supervise() {  # keeps the outside bridge up unless net.off exists
  local pid=""
  while [ ! -f "$W/done" ]; do
    if [ -f "$W/net.off" ]; then
      if [ -n "$pid" ]; then kill -- "-$pid" 2>/dev/null; pid=""; rm -f "$SOCK"; echo "[bridge] DOWN $(date +%T.%N | cut -c1-12)"; fi
    elif [ -f "$W/net.stall" ]; then
      [ -n "$pid" ] && [ ! -f "$W/stalled" ] && { kill -STOP -- "-$pid"; touch "$W/stalled"; echo "[bridge] STALLED (packets held, no RST) $(date +%T.%N | cut -c1-12)"; }
    elif [ -f "$W/stalled" ]; then
      kill -CONT -- "-$pid"; rm -f "$W/stalled"; echo "[bridge] RESUMED $(date +%T.%N | cut -c1-12)"
    elif [ -z "$pid" ] || ! kill -0 "$pid" 2>/dev/null; then
      setsid socat UNIX-LISTEN:"$SOCK",fork,unlink-early TCP:api.deepgram.com:443 &
      pid=$!; echo "[bridge] UP $(date +%T.%N | cut -c1-12)"
    fi
    sleep 0.1
  done
  [ -n "$pid" ] && kill -- "-$pid" 2>/dev/null
}
supervise &
SUP=$!
trap 'touch "$W/done"; wait $SUP 2>/dev/null' EXIT
for _ in $(seq 50); do [ -S "$SOCK" ] && break; sleep 0.1; done

case $S in
  netstall) FAULT="touch '$W/net.stall'"; RESTORE="rm -f '$W/net.stall'"; MOUNT=":" ;;
  offlinestop) FAULT="touch '$W/net.off'"; RESTORE="rm -f '$W/net.off'"; MOUNT=":" ;;
  netdrop) FAULT="touch '$W/net.off'"; RESTORE="rm -f '$W/net.off'"; MOUNT=":" ;;
  diskfull) FAULT="fallocate -l \$(( \$(df --output=avail -B1 '$W/data' | tail -1) - 65536 )) '$W/data/ballast' && df -h '$W/data' | tail -1"
            RESTORE="rm -f '$W/data/ballast' && df -h '$W/data' | tail -1"
            MOUNT="mkdir -p '$W/data' && mount -t tmpfs -o size=8m tmpfs '$W/data'" ;;
  *) echo "usage: $0 netdrop|netstall|offlinestop|diskfull [WORK_ROOT]"; exit 2 ;;
esac

unshare -rmn env SCENARIO="$S" WORK="$W" PORT=47852 VXSCRIBE_BIN="$BIN" FAULT_CMD="$FAULT" RESTORE_CMD="$RESTORE" \
  FAULT_AT="${FAULT_AT:-120}" FAULT_FRAMES="${FAULT_FRAMES:-60}" PACE_MS="${PACE_MS:-50}" OFFLINE_HOLD_S="${OFFLINE_HOLD_S:-0}" \
  bash -c "
    set -e
    ip link set lo up
    cp /etc/hosts '$W/hosts'; echo '127.0.0.1 api.deepgram.com' >> '$W/hosts'; mount --bind '$W/hosts' /etc/hosts
    $MOUNT
    socat TCP-LISTEN:443,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:'$SOCK' &
    trap 'kill \$! 2>/dev/null' EXIT
    sleep 0.3
    node '$D/faults.mjs'
  "

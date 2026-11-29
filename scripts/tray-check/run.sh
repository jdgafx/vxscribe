#!/usr/bin/env bash
# Usage: dbus-run-session -- scripts/tray-check/run.sh WORKDIR path/to/vxscribe AUDIO.wav
# A private session bus with a minimal StatusNotifierWatcher, an isolated daemon (own XDG dirs, port
# 47895, no audio server): prints the tray item's Status/Title/ToolTip/menu and its icon while idle,
# processing an upload and recording an extension-style Think out loud session. Never reaches Plasma.
# Runs inside dbus-run-session: a private session bus, so the test tray never reaches Plasma.
set -u
W=$1; BIN=$2; PORT=47895
python3 -I $(dirname "$0")/watcher.py > $W/watcher.log 2>&1 & WP=$!
sleep 1
export XDG_CONFIG_HOME=$W/config XDG_DATA_HOME=$W/data XDG_STATE_HOME=$W/state PULSE_SERVER=unix:/nonexistent/vx-tray-test
mkdir -p $XDG_CONFIG_HOME/universal-vxscribe $XDG_DATA_HOME $XDG_STATE_HOME
cat > $XDG_CONFIG_HOME/universal-vxscribe/config.json <<J
{"bind_addr":"127.0.0.1:$PORT","external_base_url":null,"default_stt_vendor":"deepgram","default_stt_model":"nova-3","default_llm_vendor":"anthropic","default_llm_model":"claude-sonnet-4-5","default_audio_format":"flac","sample_rate":16000,"auto_detect_meetings":false,"auto_detect_speakerphone":false,"bleed_window_sec":1.5,"bleed_jaccard":0.6,"default_profile":"personal","work_domains":[],"android_apk_path":null}
J
$BIN serve > $W/daemon.log 2>&1 & DP=$!
for i in $(seq 40); do curl -s -o /dev/null 127.0.0.1:$PORT/ && break; sleep 0.25; done
sleep 2
echo "bus: $DBUS_SESSION_BUS_ADDRESS"
echo "== watcher RegisteredStatusNotifierItems"; qdbus6 org.kde.StatusNotifierWatcher /StatusNotifierWatcher org.kde.StatusNotifierWatcher.RegisteredStatusNotifierItems
S=$(qdbus6 | grep -o 'org.kde.StatusNotifierItem-[0-9-]*' | head -1)
props() { for p in Id Status Category Title; do echo "$p: $(qdbus6 $S /StatusNotifierItem org.freedesktop.DBus.Properties.Get org.kde.StatusNotifierItem $p)"; done
  echo "ToolTip: $(qdbus6 --literal $S /StatusNotifierItem org.freedesktop.DBus.Properties.Get org.kde.StatusNotifierItem ToolTip | sed -E 's/\[Argument: a\(iiay\) \{[^}]*\}\]/[icon]/' | cut -c1-260)"
  busctl --user call $S /StatusNotifierItem org.freedesktop.DBus.Properties Get ss org.kde.StatusNotifierItem IconPixmap 2>/dev/null | md5sum | sed 's/^/IconPixmap md5: /'; }
echo "== idle"; props
echo "== menu labels"; busctl --user call -- $S /MenuBar com.canonical.dbusmenu GetLayout iias 0 -1 1 label | grep -o '"label" s "[^"]*"'
TOKEN=$(cat $XDG_CONFIG_HOME/universal-vxscribe/owner_token)
F=$W/memo.wav; [ -f $F ] || cp "$3" $F
curl -s -o /dev/null -w 'upload HTTP %{http_code}\n' -H "Authorization: Bearer $TOKEN" -F "file=@$F;filename=Tray check memo.wav" 127.0.0.1:$PORT/api/upload
for i in 1 2 3 4 5 6; do sleep 1; echo "== t+${i}s"; props | grep -E 'Title|IconPixmap'; done
echo "== extension-style Think out loud session over /ws/live"
timeout 25 node $(dirname "$0")/live-client.mjs $PORT $TOKEN > $W/live-client.log 2>&1 & LC=$!
for i in 2 4 6; do sleep 2; echo "== live t+${i}s"; props | grep -E 'Title|IconPixmap'; done
wait $LC; head -3 $W/live-client.log

sleep 8; echo "== after the pipeline"; props
kill $DP; wait $DP 2>/dev/null; kill $WP

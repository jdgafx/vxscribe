#!/usr/bin/env bash
# Installer test: the browser-profile scan and the per-profile step, against real Chrome
# user-data-dirs. Each folder is made by starting Chrome headless with --user-data-dir, so its
# "Local State" and Preferences are Chrome's own. No window is opened (headless, no display,
# VX_INSTALL_NO_OPEN=1), and nothing outside a temporary HOME is written.
#
#   bash installer/test/profiles.test.sh
#
# Needs Google Chrome or Chromium (VX_TEST_CHROME=<binary> to choose), Node 22+, and cargo (it
# builds the vxscribe binary unless VX_TEST_BIN points at one).
# shellcheck disable=SC2016,SC2031  # JavaScript in single quotes; install.sh is sourced in subshells on purpose
set -euo pipefail

REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
TOOL="$REPO/installer/tools/browser-profiles.mjs"
EXT_ID=ceoaaengebmlofhfbgihcbcpbpjoemak

pass=0; fail=0
check() {
  local what=$1; shift
  if "$@"; then pass=$((pass + 1)); printf '  ok    %s\n' "$what"
  else fail=$((fail + 1)); printf '  FAIL  %s\n' "$what"; fi
}

CHROME=${VX_TEST_CHROME:-}
if [ -z "$CHROME" ]; then
  for c in /opt/google/chrome/chrome google-chrome-stable google-chrome chromium chromium-browser; do
    if command -v "$c" >/dev/null 2>&1; then CHROME=$(command -v "$c"); break; fi
  done
fi
[ -n "$CHROME" ] || { echo "profiles.test.sh: no Chrome or Chromium found (set VX_TEST_CHROME)" >&2; exit 1; }
case "$CHROME" in /snap/*) echo "profiles.test.sh: a snap browser cannot use a temporary folder; set VX_TEST_CHROME to a non-snap Chrome" >&2; exit 1 ;; esac
node -e 'if (typeof WebSocket !== "function") process.exit(1)' || { echo "profiles.test.sh: Node 22 or newer is needed" >&2; exit 1; }

BIN=${VX_TEST_BIN:-}
if [ -z "$BIN" ]; then
  echo "building vxscribe (cargo build -p vx-app) ..."
  (cd "$REPO" && VXSCRIBE_ALLOW_NO_GOOGLE=1 cargo build -q -p vx-app)
  BIN="${CARGO_TARGET_DIR:-$REPO/target}/debug/vxscribe"
fi
[ -x "$BIN" ] || { echo "profiles.test.sh: no vxscribe binary at $BIN" >&2; exit 1; }
TEST_BIN=$BIN   # install.sh's set_paths sets its own BIN

T=$(mktemp -d "${TMPDIR:-/tmp}/vx-profiles-test.XXXXXX")
PIDS=()
cleanup() {
  local p
  for p in ${PIDS[@]+"${PIDS[@]}"}; do kill "$p" 2>/dev/null || true; done
  rm -rf "$T"
}
trap cleanup EXIT

# Everything below runs with a temporary HOME and no display.
export HOME="$T/home"
unset XDG_CONFIG_HOME XDG_DATA_HOME DISPLAY WAYLAND_DISPLAY VX_CHROME_USER_DATA_DIR VX_CHROME_CDP_PORT VX_CHROME_BIN
# Chrome finds the desktop's Wayland socket on its own (XDG_SESSION_TYPE, XDG_RUNTIME_DIR): take
# both away too, so even a non-headless start could not draw on the real desktop.
export XDG_SESSION_TYPE=tty
mkdir -p "$T/run"; chmod 700 "$T/run"; export XDG_RUNTIME_DIR="$T/run"
# Only the folders made here: not the folders of browsers that happen to be running on this computer.
export VX_PROFILES_NO_PROCESS_DIRS=1
mkdir -p "$HOME"

# Start headless Chrome on a folder; sets CHROME_PORT (the DevTools port it opened). Not run in
# $(...), so the PID reaches PIDS and the cleanup can stop it.
start_chrome() {
  local dir=$1 profile=$2 i
  rm -f "$dir/DevToolsActivePort"
  "$CHROME" --headless=new --user-data-dir="$dir" --profile-directory="$profile" --remote-debugging-port=0 \
    --no-first-run --no-default-browser-check --disable-gpu about:blank >"$T/chrome-$(basename "$dir").log" 2>&1 &
  PIDS+=("$!")
  for i in $(seq 1 300); do
    [ -s "$dir/DevToolsActivePort" ] && { CHROME_PORT=$(head -n 1 "$dir/DevToolsActivePort"); return 0; }
    sleep 0.1
  done
  echo "Chrome did not start on $dir (log: $T/chrome-$(basename "$dir").log)" >&2; return 1
}
# Close it the way a user would (Browser.close), so it writes Local State and Preferences.
stop_chrome() {
  local port=$1 dir=$2 i
  node --input-type=module -e '
    const v = await (await fetch(`http://127.0.0.1:${process.argv[1]}/json/version`)).json();
    const ws = new WebSocket(v.webSocketDebuggerUrl);
    ws.onopen = () => ws.send(JSON.stringify({ id: 1, method: "Browser.close" }));
    ws.onclose = () => process.exit(0);
    setTimeout(() => process.exit(0), 5000);' "$port" >/dev/null 2>&1 || true
  for i in $(seq 1 100); do [ -L "$dir/SingletonLock" ] || return 0; sleep 0.1; done
  echo "Chrome on $dir did not close" >&2; return 1
}
# Make profiles the way a user does: start Chrome on the folder, then quit it (SIGTERM is a normal
# quit on Linux: Chrome writes Local State and Preferences). No DevTools here: Chrome refuses
# remote debugging on its own default folder, which is one of the folders made below.
make_profiles() {
  local dir=$1 profile pid i; shift
  for profile in "$@"; do
    "$CHROME" --headless=new --user-data-dir="$dir" --profile-directory="$profile" \
      --no-first-run --no-default-browser-check --disable-gpu about:blank >>"$T/chrome-make.log" 2>&1 &
    pid=$!; PIDS+=("$pid")
    for i in $(seq 1 300); do [ -s "$dir/$profile/Preferences" ] && break; sleep 0.1; done
    sleep 1
    kill -TERM "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
}

echo "making real Chrome user-data-dirs with $("$CHROME" --version 2>/dev/null | tail -n 1)"
DIR_STD="$HOME/.config/google-chrome"      # the Google Chrome default folder (under this HOME)
DIR_CUSTOM="$HOME/.chrome-test-a"          # a custom folder the scan finds by name
DIR_ELSE="$T/elsewhere/vx test b"          # a folder found only through VX_CHROME_USER_DATA_DIR
DIR_SKIP="$HOME/.chrome-test-unpicked"     # listed, but not picked
make_profiles "$DIR_STD" Default
make_profiles "$DIR_CUSTOM" Default "Profile 1"
make_profiles "$DIR_ELSE" Default
make_profiles "$DIR_SKIP" Default
for d in "$DIR_STD" "$DIR_CUSTOM" "$DIR_ELSE" "$DIR_SKIP"; do
  check "Chrome wrote Local State in $(basename "$d")" test -s "$d/Local State"
done

# The extension, built the way the installer builds it.
(cd "$REPO/extension" && node scripts/build.mjs >/dev/null)
EXT_DIR="$HOME/.local/share/vxscribe-app/extension"
mkdir -p "$EXT_DIR"; cp -R "$REPO/extension/dist/." "$EXT_DIR/"

# ------------------------------------------------------------------------------- the scan
export VX_CHROME_USER_DATA_DIR="$DIR_ELSE"
LIST=$(node "$TOOL" list --tsv --ext "$EXT_DIR" --dir "$DIR_ELSE")
row_for() { awk -F'\t' -v d="$1" -v p="$2" '$4 == d && $5 == p' <<<"$LIST"; }
field() { cut -f"$1" <<<"$2"; }
R_STD=$(row_for "$DIR_STD" Default)
R_C0=$(row_for "$DIR_CUSTOM" Default)
R_C1=$(row_for "$DIR_CUSTOM" "Profile 1")
R_ELSE=$(row_for "$DIR_ELSE" Default)
R_SKIP=$(row_for "$DIR_SKIP" Default)
check "scan lists the Google Chrome default folder" test -n "$R_STD"
check "  ... named Google Chrome" test "$(field 2 "$R_STD")" = "Google Chrome"
check "scan lists both profiles of a custom ~/.chrome-* folder" test -n "$R_C0" -a -n "$R_C1"
check "  ... as a custom folder" grep -q "custom folder" <<<"$(field 2 "$R_C0")"
check "scan lists a folder given as VX_CHROME_USER_DATA_DIR (with a space in its path)" test -n "$R_ELSE"
check "scan lists the unpicked folder too" test -n "$R_SKIP"
check "profiles have their Local State names" test "$(field 6 "$R_C1")" != -
check "not signed in shows as -" test "$(field 7 "$R_C0")" = -
check "VX shows as not loaded" test "$(field 8 "$R_STD")" = no
check "nothing shows as running after Chrome closed" test "$(field 9 "$R_C0")" = -
JSON_N=$(node "$TOOL" list --json --dir "$DIR_ELSE" | node -e 'let s="";process.stdin.on("data",d=>s+=d).on("end",()=>console.log(JSON.parse(s).length))')
check "--json lists as many profiles as --tsv" test "$JSON_N" = "$(wc -l <<<"$LIST")"

# -------------------------------------------------------- the installer's profile step
# Picks: the standard folder, both custom profiles and the VX_CHROME_USER_DATA_DIR folder.
PICK="$(field 1 "$R_STD"),$(field 1 "$R_C0")-$(field 1 "$R_C1"),$(field 1 "$R_ELSE")"
if [ "$(( $(field 1 "$R_C1") - $(field 1 "$R_C0") ))" != 1 ]; then PICK="$(field 1 "$R_STD"),$(field 1 "$R_C0"),$(field 1 "$R_C1"),$(field 1 "$R_ELSE")"; fi
STEP_OUT=$(
  # shellcheck disable=SC1091
  source "$REPO/install.sh"
  OS=linux; set_paths
  SRC=$REPO; BIN=$TEST_BIN; TTY_OK=0; NO_OPEN=1; OPEN_BROWSER=1; DRY_RUN=0; PROFILES_ARG=$PICK
  mkdir -p "$APP_DIR"; : >"$MANIFEST.new"
  browser_profiles_step
  printf '%s\n' "--- notes" "$SUMMARY_NOTES" "--- recorded" "$(cat "$MANIFEST.new")"
) || { echo "$STEP_OUT"; check "browser_profiles_step ran" false; }
HOST=com.vxscribe.daemon.json
for d in "$DIR_STD" "$DIR_CUSTOM" "$DIR_ELSE"; do
  check "pairing helper manifest written in $(basename "$d")" test -s "$d/NativeMessagingHosts/$HOST"
  check "  ... allows only the VX Scribe extension" grep -q "\"chrome-extension://$EXT_ID/\"" "$d/NativeMessagingHosts/$HOST"
  check "  ... and is listed for the uninstaller" grep -qxF "$d/NativeMessagingHosts/$HOST" <<<"$STEP_OUT"
done
WRAPPER=$(node -e 'console.log(JSON.parse(require("fs").readFileSync(process.argv[1],"utf8")).path)' "$DIR_STD/NativeMessagingHosts/$HOST")
check "the manifest points at the wrapper under this HOME" test "${WRAPPER#"$HOME"/}" != "$WRAPPER" -a -x "$WRAPPER"
check "the unpicked folder got no manifest" test ! -e "$DIR_SKIP/NativeMessagingHosts/$HOST"
check "the step says the picked profiles are not loaded yet (no automatic install)" grep -q "not loaded yet" <<<"$STEP_OUT"
check "  ... and leaves the Load unpacked steps in the notes" grep -q "Load unpacked › $EXT_DIR" <<<"$STEP_OUT"
check "no profile is reported as loaded" test -z "$(grep '✓ .*: loaded' <<<"$STEP_OUT" || true)"
check "the step lists the profiles it saw" grep -q "$DIR_SKIP" <<<"$STEP_OUT"
BAD=$(
  source "$REPO/install.sh"
  OS=linux; set_paths; SRC=$REPO; BIN=$TEST_BIN; TTY_OK=0; NO_OPEN=1; DRY_RUN=0; PROFILES_ARG=999
  browser_profiles_step 2>&1
) && rc=0 || rc=$?
check "--profiles with a number not in the list fails" test "$rc" != 0
check "  ... saying which numbers are valid" grep -q "numbers from 1 to" <<<"$BAD"
choice() { (source "$REPO/install.sh"; parse_profile_choice "$1" "$2" | tr '\n' ' '); }
check "choice: all" test "$(choice all 3)" = "1 2 3 "
check "choice: empty answer is all" test "$(choice '' 2)" = "1 2 "
check "choice: none" test -z "$(choice none 3)"
check "choice: list and range, sorted, no repeats" test "$(choice '3, 1-2 2' 4)" = "1 2 3 "
check "choice: rejects words" test -z "$(choice 'abc' 4 2>/dev/null || true)"

# ------------------------------------------------------------- check reads Preferences
rc=0; node "$TOOL" check --dir "$DIR_CUSTOM" --profile Default --ext "$EXT_DIR" >/dev/null || rc=$?
check "check: a profile without VX Scribe exits 1" test "$rc" = 1
# A DevTools load (Extensions.loadUnpacked over --remote-debugging-pipe) is only for that session:
# check must not count it as installed.
node --input-type=module -e '
  import { spawn } from "node:child_process";
  const [chrome, dir, ext] = process.argv.slice(1);
  const p = spawn(chrome, ["--headless=new", `--user-data-dir=${dir}`, "--remote-debugging-pipe", "--enable-unsafe-extension-debugging",
    "--no-first-run", "--no-default-browser-check", "--disable-gpu", "about:blank"], { stdio: ["ignore", "ignore", "ignore", "pipe", "pipe"] });
  let buf = "", n = 0; const waits = new Map();
  p.stdio[4].on("data", (d) => { buf += d; let i; while ((i = buf.indexOf("\0")) >= 0) { const m = JSON.parse(buf.slice(0, i)); buf = buf.slice(i + 1); waits.get(m.id)?.(m); } });
  const send = (method, params = {}) => new Promise((r) => { waits.set(++n, r); p.stdio[3].write(JSON.stringify({ id: n, method, params }) + "\0"); });
  const r = await send("Extensions.loadUnpacked", { path: ext });
  if (r.result?.id !== "ceoaaengebmlofhfbgihcbcpbpjoemak") { console.error(JSON.stringify(r)); process.exit(1); }
  await send("Browser.close"); await new Promise((res) => p.on("exit", res));' "$CHROME" "$DIR_SKIP" "$EXT_DIR"
rc=0; msg=$(node "$TOOL" check --dir "$DIR_SKIP" --profile Default --ext "$EXT_DIR") || rc=$?
check "check: a DevTools (session-only) load exits 3, not 0" test "$rc" = 3
check "  ... and says so" grep -q "session only" <<<"$msg"
check "scan shows it as session, not loaded" test "$(field 8 "$(awk -F'\t' -v d="$DIR_SKIP" '$4 == d' <<<"$(node "$TOOL" list --tsv)")")" = session

# ------------------------------------------- open: chrome://extensions over a DevTools port
start_chrome "$DIR_ELSE" Default; PORT=$CHROME_PORT
R_RUN=$(awk -F'\t' -v d="$DIR_ELSE" '$4 == d && $5 == "Default"' <<<"$(node "$TOOL" list --tsv --dir "$DIR_ELSE")")
check "scan sees the running browser" test "$(field 9 "$R_RUN")" = running
check "  ... and its DevTools port" test "$(field 10 "$R_RUN")" = "$PORT"
OPEN=$(node "$TOOL" open --dir "$DIR_ELSE" --profile Default)
check "open uses the DevTools port and turns Developer mode on" grep -q "over DevTools port $PORT; Developer mode: turned on" <<<"$OPEN"
PAGES=$(node -e 'fetch(`http://127.0.0.1:${process.argv[1]}/json/list`).then(r=>r.json()).then(l=>console.log(l.map(t=>t.url).join(" ")))' "$PORT")
check "  ... and chrome://extensions is open in that browser" grep -q "chrome://extensions/" <<<"$PAGES"
stop_chrome "$PORT" "$DIR_ELSE"
DEVMODE=$(node -e 'const j=JSON.parse(require("fs").readFileSync(process.argv[1],"utf8")); console.log(j.extensions?.ui?.developer_mode === true)' "$DIR_ELSE/Default/Preferences")
check "  ... Chrome saved Developer mode on in that profile" test "$DEVMODE" = true

# ---------------------------- a fixed DevTools port, read from the browser's command line
# Chrome writes no DevToolsActivePort for a fixed port, and its process title is one string with
# the URL after the last flag: the scan must still get the folder and the port right.
free_port() { node -e 'const s=require("net").createServer().listen(0,"127.0.0.1",()=>{console.log(s.address().port);s.close()})'; }
for order in folder-last port-last; do
  FP=$(free_port)
  if [ "$order" = folder-last ]; then flags=(--remote-debugging-port="$FP" --user-data-dir="$DIR_ELSE")
  else flags=(--user-data-dir="$DIR_ELSE" --remote-debugging-port="$FP"); fi
  "$CHROME" --headless=new --no-first-run --no-default-browser-check --disable-gpu "${flags[@]}" about:blank >>"$T/chrome-fixed.log" 2>&1 &
  PIDS+=("$!")
  for i in $(seq 1 300); do curl -fs -o /dev/null "http://127.0.0.1:$FP/json/version" && break; sleep 0.1; done
  R_FIX=$(awk -F'\t' -v d="$DIR_ELSE" '$4 == d && $5 == "Default"' <<<"$(node "$TOOL" list --tsv --dir "$DIR_ELSE")")
  check "fixed port with the $order: scan reads port $FP from the command line" test "$(field 10 "$R_FIX")" = "$FP"
  stop_chrome "$FP" "$DIR_ELSE"
done

echo
echo "profiles.test.sh: $pass passed, $fail failed"
[ "$fail" = 0 ]

#!/usr/bin/env bash
# VX Scribe uninstaller for Linux and macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/jdgafx/vxscribe/main/uninstall.sh | bash                 # keeps your recordings
#   curl -fsSL https://raw.githubusercontent.com/jdgafx/vxscribe/main/uninstall.sh | bash -s -- --purge   # deletes them too
#   bash uninstall.sh [--purge] [--dry-run] [--force]                  # from a checkout
#
# Removes the autostart (systemd user service / launchd agent), the vxscribe binary, the Chrome
# pairing helper and the installed extension folder. Recordings, meetings, the database and your
# settings stay where they are unless you pass --purge. Chrome itself keeps the extension listed
# until you remove it on chrome://extensions (Chrome does not let a script do that).
VX_INSTALL_BASE="${VX_INSTALL_BASE:-https://raw.githubusercontent.com/jdgafx/vxscribe/main}"

set -euo pipefail

PURGE=0
DRY_RUN=0
FORCE=0
FORCE_OS=""
OS=""

if [ -t 1 ]; then
  C_RESET=$'\033[0m'; C_BOLD=$'\033[1m'; C_RED=$'\033[31m'; C_GREEN=$'\033[32m'; C_YELLOW=$'\033[33m'; C_DIM=$'\033[2m'
else
  C_RESET=""; C_BOLD=""; C_RED=""; C_GREEN=""; C_YELLOW=""; C_DIM=""
fi
say() { printf '  %s\n' "$*"; }
ok() { printf '  %s✓%s %s\n' "$C_GREEN" "$C_RESET" "$*"; }
warn() { printf '  %s!%s %s\n' "$C_YELLOW" "$C_RESET" "$*" >&2; }
die() { printf '\n  %s✗ %s%s\n' "$C_RED" "$*" "$C_RESET" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }
run() {
  if [ "$DRY_RUN" = 1 ]; then printf '    %s[dry-run]%s %s\n' "$C_DIM" "$C_RESET" "$*"; return 0; fi
  "$@"
}

usage() {
  cat <<'EOF'
VX Scribe uninstaller (Linux and macOS)

  bash uninstall.sh [--purge] [--dry-run] [--force]

  --purge     also delete recordings, meetings, the database and settings (sign-ins, keys)
  --dry-run   print what would be removed; change nothing
  --force     stop the daemon even while it is recording
  --os X      with --dry-run: linux or macos
EOF
}

set_paths() {
  BIN="$HOME/.local/bin/vxscribe"
  XDG_CONFIG="${XDG_CONFIG_HOME:-$HOME/.config}"
  XDG_DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
  XDG_STATE="${XDG_STATE_HOME:-$HOME/.local/state}"
  VX_CONFIG_DIR="$XDG_CONFIG/universal-vxscribe"
  VX_DATA_DIR="$XDG_DATA/universal-vxscribe"
  VX_STATE_DIR="$XDG_STATE/universal-vxscribe"
  if [ "$OS" = macos ]; then
    APP_DIR="$HOME/Library/Application Support/VX Scribe"
    PLIST="$HOME/Library/LaunchAgents/com.vxscribe.daemon.plist"
  else
    APP_DIR="$XDG_DATA/vxscribe-app"
    UNIT="$XDG_CONFIG/systemd/user/vxscribe.service"
    DESKTOP_AUTOSTART="$XDG_CONFIG/autostart/vxscribe.desktop"
  fi
  MANIFEST="$APP_DIR/installed-files.txt"
}

recording_active() {
  local token_file="$VX_CONFIG_DIR/owner_token" port="" h=""
  [ -r "$token_file" ] || return 1
  if [ -f "$VX_CONFIG_DIR/config.json" ]; then
    port=$(grep -o '"bind_addr"[[:space:]]*:[[:space:]]*"[^"]*"' "$VX_CONFIG_DIR/config.json" | sed -E 's/.*:([0-9]+)"$/\1/' || true)
  fi
  h=$(curl -fsS --max-time 3 -H "Authorization: Bearer $(cat "$token_file")" "http://127.0.0.1:${port:-47821}/api/health" 2>/dev/null || true)
  case "$h" in *'"recording_active":true'*) return 0 ;; esac
  return 1
}

# Remove one installed file, but only a VX Scribe one (never a directory, never outside $HOME).
remove_file() {
  local f=$1
  case "$f" in "$HOME"/*) ;; *) warn "skipped (outside your home folder): $f"; return 0 ;; esac
  [ -e "$f" ] || [ -L "$f" ] || return 0
  [ -d "$f" ] && [ ! -L "$f" ] && return 0
  run rm -f "$f"
  ok "Removed $f"
}

stop_autostart() {
  if [ "$OS" = macos ]; then
    run launchctl bootout "gui/$(id -u)/com.vxscribe.daemon" 2>/dev/null || true
    remove_file "$PLIST"
    return
  fi
  if have systemctl && systemctl --user show-environment >/dev/null 2>&1; then
    if [ "$DRY_RUN" = 1 ] || systemctl --user cat vxscribe.service >/dev/null 2>&1; then
      run systemctl --user disable --now vxscribe.service 2>/dev/null || true
      ok "Stopped and disabled vxscribe.service"
    fi
    remove_file "$UNIT"
    run systemctl --user daemon-reload
    run systemctl --user reset-failed vxscribe.service 2>/dev/null || true
  else
    remove_file "$UNIT"
  fi
  remove_file "$DESKTOP_AUTOSTART"
  # A daemon started outside the service manager (autostart entry): only this install's binary,
  # never another vxscribe (a test instance, another checkout).
  if [ "$DRY_RUN" = 0 ] && pgrep -u "$(id -u)" -f "^$BIN serve" >/dev/null 2>&1; then
    pkill -u "$(id -u)" -f "^$BIN serve" 2>/dev/null || true
    ok "Stopped the running vxscribe"
  fi
}

native_host_manifests() {
  if [ "$OS" = macos ]; then
    local base="$HOME/Library/Application Support"
    printf '%s\n' "$base/Google/Chrome/NativeMessagingHosts/com.vxscribe.daemon.json" \
      "$base/Google/Chrome Beta/NativeMessagingHosts/com.vxscribe.daemon.json" \
      "$base/Chromium/NativeMessagingHosts/com.vxscribe.daemon.json" \
      "$base/BraveSoftware/Brave-Browser/NativeMessagingHosts/com.vxscribe.daemon.json"
  else
    local b
    for b in google-chrome google-chrome-beta chromium BraveSoftware/Brave-Browser; do
      printf '%s\n' "$XDG_CONFIG/$b/NativeMessagingHosts/com.vxscribe.daemon.json"
    done
  fi
}

parse_args() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --purge) PURGE=1 ;;
      --dry-run) DRY_RUN=1 ;;
      --force) FORCE=1 ;;
      --os) shift; FORCE_OS=${1:-} ;;
      -h|--help) usage; exit 0 ;;
      *) usage >&2; die "Unknown option: $1" ;;
    esac
    shift
  done
}

main() {
  parse_args "$@"
  case "$(uname -s)" in
    Linux) OS=linux ;;
    Darwin) OS=macos ;;
    *) die "This uninstaller is for Linux and macOS. On Windows use uninstall.ps1." ;;
  esac
  if [ -n "$FORCE_OS" ]; then
    [ "$DRY_RUN" = 1 ] || die "--os only works together with --dry-run"
    OS=$FORCE_OS
  fi
  set_paths

  printf '%s  VX Scribe uninstaller%s\n\n' "$C_BOLD" "$C_RESET"
  [ "$DRY_RUN" = 1 ] && printf '  %sDRY RUN: nothing will be changed.%s\n\n' "$C_YELLOW" "$C_RESET"

  if [ "$FORCE" = 0 ] && recording_active; then
    die "VX Scribe is recording right now. Run this again when the recording has ended, or pass --force (the recording so far is kept on disk)."
  fi

  stop_autostart

  # Files the installer listed, then the known places (an install made before the list existed).
  local f
  if [ -f "$MANIFEST" ]; then
    while IFS= read -r f; do
      [ -n "$f" ] && remove_file "$f"
    done <"$MANIFEST"
  fi
  remove_file "$BIN"
  remove_file "$BIN.prev"
  while IFS= read -r f; do
    remove_file "$f"
    # The pairing step makes NativeMessagingHosts (and the browser folder, for a browser that is
    # not installed) for each browser: remove them again when nothing else is in them.
    # rmdir only removes an empty folder, and the walk stops at the first one that is not.
    if [ "$DRY_RUN" = 0 ]; then
      d=$(dirname "$f")
      for _ in 1 2 3; do rmdir "$d" 2>/dev/null || break; d=$(dirname "$d"); done
    fi
  done < <(native_host_manifests)
  if [ -d "$VX_CONFIG_DIR/native-host" ]; then
    run rm -rf "$VX_CONFIG_DIR/native-host"
    ok "Removed the Chrome pairing helper ($VX_CONFIG_DIR/native-host)"
  fi
  # The copies the installer made for snap and flatpak browsers (they cannot read ~/.local).
  for d in "$HOME"/snap/*/common/vxscribe-extension "$HOME"/.var/app/*/vxscribe-extension; do
    [ -f "$d/manifest.json" ] || continue
    run rm -rf "$d"
    ok "Removed the extension copy for a sandboxed browser ($d)"
  done
  if [ -d "$APP_DIR" ]; then
    run rm -rf "$APP_DIR"
    ok "Removed the installed extension, build source and logs ($APP_DIR)"
  fi

  if [ "$PURGE" = 1 ]; then
    local d
    for d in "$VX_DATA_DIR" "$VX_CONFIG_DIR" "$VX_STATE_DIR"; do
      if [ -d "$d" ]; then run rm -rf "$d"; ok "Deleted $d"; fi
    done
    say ""
    say "${C_BOLD}Everything is gone, including recordings, meetings and settings.${C_RESET}"
  else
    say ""
    say "${C_BOLD}Kept your data${C_RESET} (delete it with --purge, or by hand):"
    say "  Recordings  $VX_DATA_DIR/recordings"
    say "  Meetings    $VX_DATA_DIR/meetings  (transcripts and notes)"
    say "  Database    $VX_DATA_DIR/vxscribe.db"
    say "  Settings    $VX_CONFIG_DIR  (sign-ins and API keys)"
  fi
  say ""
  say "Last step, in Chrome: open chrome://extensions and click Remove on VX Scribe."
  say "Rust, Node and system packages the installer added are left in place."
}

main "$@"

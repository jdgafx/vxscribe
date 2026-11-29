#!/usr/bin/env bash
# VX Scribe installer for Linux and macOS: a step-by-step terminal wizard.
#
#   curl -fsSL https://raw.githubusercontent.com/jdgafx/vxscribe/main/install.sh | bash   # from the web
#   bash install.sh                                           # from a checkout of the repo
#
# It installs what the build needs (Rust via rustup, Node, a C compiler, the audio libraries),
# builds the vxscribe daemon and the Chrome extension, installs the daemon to ~/.local/bin,
# starts it at login (systemd user service on Linux, launchd agent on macOS), registers the
# Chrome pairing helper, lists every Chrome-family browser profile on the computer, and walks
# you through loading the extension in the profiles you pick.
# Run it again to update in place. Options: bash install.sh --help
#
# VX_INSTALL_BASE is where install.sh, uninstall.sh, install.ps1 and uninstall.ps1 are served from.
# The default is this repository's GitHub raw URL. For a fork, set it to
# https://raw.githubusercontent.com/<owner>/<repo>/<branch>: the installer then clones
# https://github.com/<owner>/<repo>.git at <branch>. Any other host: also set VX_REPO_URL.
VX_INSTALL_BASE="${VX_INSTALL_BASE:-https://raw.githubusercontent.com/jdgafx/vxscribe/main}"

set -euo pipefail

# ----------------------------------------------------------------------------------------------
# Settings (environment variables; all optional)
#   VX_REPO_URL              git URL to build from when not run from a checkout
#   VX_REF                   branch or tag to build (default: from VX_INSTALL_BASE, else main)
#   VX_BUILD_ENV_FILE        file with VXSCRIBE_GOOGLE_CLIENT_ID= / VXSCRIBE_GOOGLE_CLIENT_SECRET=
#                            lines for a build with the built-in Google sign-in (only those two
#                            lines are read; the file is never sourced)
#   VX_CHROME_BIN            browser program for profiles in custom --user-data-dir folders
#                            (default: the first Google Chrome found)
#   VX_CHROME_USER_DATA_DIR  a --user-data-dir folder to list even when the scan doesn't find it
#   VX_CHROME_CDP_PORT       DevTools port of the browser running VX_CHROME_USER_DATA_DIR, for
#                            when its process can't be read (a running browser's port is found
#                            from its command line otherwise)
#   VX_IMAGE_PROTOCOL        kitty | iterm | sixel | viewer | none (default: detected)
#   VX_RECORDING_WAIT_MIN    minutes to wait for a running recording to end (default 180)
#   VX_INSTALL_NO_OPEN=1     never open a window: no image viewer, no file manager, no browser
#                            window; automatic when there is no terminal, and for tests
# ----------------------------------------------------------------------------------------------

NODE_VERSION="22.22.0"   # used only when no Node >= 18 is installed
MIN_RUST_MINOR=85        # edition 2024 needs Rust 1.85+
EXTENSION_ID="ceoaaengebmlofhfbgihcbcpbpjoemak"
TOTAL_STEPS=8

DRY_RUN=0
ASSUME_YES=0
OPEN_BROWSER=1
RESTART_NOW=0
ALLOW_NO_GOOGLE=0
SKIP_OPTIONAL_PKGS="${VX_SKIP_OPTIONAL_PACKAGES:-0}"
FORCE_OS=""
WAIT_MIN="${VX_RECORDING_WAIT_MIN:-180}"
NO_OPEN="${VX_INSTALL_NO_OPEN:-0}"
PROFILES_ARG=""

OS=""
TTY_OK=0
STEP=0
LOG_FILE=""
SRC=""
GOOGLE_MODE=""
SUDO=""
PKG=""
SUMMARY_NOTES=""

usage() {
  cat <<'EOF'
VX Scribe installer (Linux and macOS)

  bash install.sh [options]
  curl -fsSL "$VX_INSTALL_BASE/install.sh" | bash -s -- [options]

Options
  -y, --yes          no pauses (also automatic when there is no terminal)
  --dry-run          print what would be done; change nothing
  --os linux|macos   with --dry-run: walk through the other system's steps
  --profiles all|none|<list>
                     browser profiles to load VX Scribe in, by their number in the list the
                     installer prints (like 1,3 or 2-5); without a terminal or with --yes: all
  --no-browser       don't open Chrome, the file manager or the image viewer
  --restart-now      don't wait for a running recording to end before restarting the daemon
                     (the daemon finishes an interrupted recording when it starts again)
  --no-optional-packages
                     skip the audio development headers (the build doesn't need them)
  --allow-no-google  allow replacing a build that has the built-in Google sign-in with one
                     that doesn't
  -h, --help         this help

Uninstall: bash uninstall.sh   (keeps your recordings; --purge deletes them too)
EOF
}

# ---------------------------------------------------------------------------------- terminal UI
if [ -t 1 ]; then
  C_RESET=$'\033[0m'; C_BOLD=$'\033[1m'; C_DIM=$'\033[2m'
  C_RED=$'\033[31m'; C_GREEN=$'\033[32m'; C_YELLOW=$'\033[33m'; C_CYAN=$'\033[36m'
else
  C_RESET=""; C_BOLD=""; C_DIM=""; C_RED=""; C_GREEN=""; C_YELLOW=""; C_CYAN=""
fi

cols() { local c; c=$(tput cols 2>/dev/null || echo 80); [ "$c" -gt 100 ] && c=100; echo "$c"; }
line() { printf '%s\n' "$*"; }
say() { printf '  %s\n' "$*"; }
ok() { printf '  %s✓%s %s\n' "$C_GREEN" "$C_RESET" "$*"; }
info() { printf '  %s•%s %s\n' "$C_CYAN" "$C_RESET" "$*"; }
warn() { printf '  %s!%s %s\n' "$C_YELLOW" "$C_RESET" "$*" >&2; }
note() { SUMMARY_NOTES="${SUMMARY_NOTES}  - $*"$'\n'; }
die() {
  printf '\n  %s✗ %s%s\n' "$C_RED" "$*" "$C_RESET" >&2
  [ -n "$LOG_FILE" ] && [ -s "$LOG_FILE" ] && printf '  Full log: %s\n' "$LOG_FILE" >&2
  exit 1
}

rule() { local n; n=$(cols); printf '%s' "$C_DIM"; printf '─%.0s' $(seq 1 "$n"); printf '%s\n' "$C_RESET"; }

progress_bar() {
  local done_steps=$1 width=30 filled
  filled=$(( done_steps * width / TOTAL_STEPS ))
  printf '['
  [ "$filled" -gt 0 ] && printf '█%.0s' $(seq 1 "$filled")
  [ "$filled" -lt "$width" ] && printf '░%.0s' $(seq 1 $(( width - filled )))
  printf '] %d/%d' "$done_steps" "$TOTAL_STEPS"
}

step() {
  STEP=$((STEP + 1))
  printf '\n'
  rule
  printf '%s Step %d of %d  %s%s   %s%s%s\n' "$C_BOLD" "$STEP" "$TOTAL_STEPS" "$*" "$C_RESET" "$C_DIM" "$(progress_bar $((STEP - 1)))" "$C_RESET"
  rule
}

pause() {
  # Wait for Enter on the real terminal (stdin is the script itself under curl | bash).
  [ "$TTY_OK" = 1 ] || return 0
  printf '\n  %s%s%s ' "$C_BOLD" "${1:-Press Enter to continue}" "$C_RESET"
  local _reply
  IFS= read -r _reply </dev/tty || true
}

# Run a command, or only print it in --dry-run.
run() {
  if [ "$DRY_RUN" = 1 ]; then
    printf '    %s[dry-run]%s %s\n' "$C_DIM" "$C_RESET" "$*"
    return 0
  fi
  "$@"
}

# Run a long command with its output in the log and a live status line on screen.
run_logged() {
  local label=$1; shift
  if [ "$DRY_RUN" = 1 ]; then
    printf '    %s[dry-run]%s %s\n' "$C_DIM" "$C_RESET" "$*"
    return 0
  fi
  printf '\n$ %s\n' "$*" >>"$LOG_FILE"
  local start=$SECONDS rc=0
  if [ -t 1 ]; then
    "$@" >>"$LOG_FILE" 2>&1 &
    # shellcheck disable=SC1003  # a backslash, not an escaped quote
    local pid=$! spin='|/-\' i=0 last width
    # Keep the status on one line: a wrapped line would not be overwritten by \r.
    width=$(( $(cols) - ${#label} - 18 ))
    [ "$width" -ge 10 ] || width=10
    while kill -0 "$pid" 2>/dev/null; do
      last=$(tail -n 1 "$LOG_FILE" 2>/dev/null | tr -d '\r' | cut -c1-"$width")
      printf '\r\033[K  %s %s (%ds)  %s%s%s' "${spin:i++%4:1}" "$label" $((SECONDS - start)) "$C_DIM" "$last" "$C_RESET"
      sleep 0.2
    done
    wait "$pid" || rc=$?
    printf '\r\033[K'
  else
    say "$label ..."
    "$@" >>"$LOG_FILE" 2>&1 || rc=$?
  fi
  if [ "$rc" -ne 0 ]; then
    printf '  %s✗ %s failed (exit %d). Last lines of the log:%s\n' "$C_RED" "$label" "$rc" "$C_RESET" >&2
    tail -n 30 "$LOG_FILE" | sed 's/^/    /' >&2
    die "$label failed"
  fi
  ok "$label ($((SECONDS - start))s)"
}

have() { command -v "$1" >/dev/null 2>&1; }

# ----------------------------------------------------------------------------------- images
image_protocol() {
  if [ -n "${VX_IMAGE_PROTOCOL:-}" ]; then echo "$VX_IMAGE_PROTOCOL"; return; fi
  [ -t 1 ] || { echo viewer; return; }
  # tmux and screen swallow image escapes unless set up for passthrough.
  if [ -n "${TMUX:-}" ] || [[ "${TERM:-}" == screen* ]] || [[ "${TERM:-}" == tmux* ]]; then echo viewer; return; fi
  if [ "${TERM:-}" = xterm-kitty ] || [ -n "${KITTY_WINDOW_ID:-}" ] || [ "${TERM_PROGRAM:-}" = ghostty ]; then echo kitty; return; fi
  if [ "${TERM_PROGRAM:-}" = iTerm.app ] || [ "${LC_TERMINAL:-}" = iTerm2 ] || [ "${TERM_PROGRAM:-}" = WezTerm ]; then echo iterm; return; fi
  if [ -n "${KONSOLE_VERSION:-}" ] || [[ "${TERM:-}" == foot* ]] || [[ "${TERM:-}" == mlterm* ]] || [[ "${TERM:-}" == *sixel* ]]; then
    if have img2sixel || have magick || have convert; then echo sixel; return; fi
  fi
  echo viewer
}

show_image() {
  local file=$1 proto
  [ -f "$file" ] || { warn "picture missing: $file"; return 0; }
  proto=$(image_protocol)
  [ "$OPEN_BROWSER" = 1 ] || [ "$proto" != viewer ] || proto=none
  case "$proto" in
    kitty)
      local data chunk more first=1 c st
      st=$(printf '\033\134')   # ESC + backslash ends each kitty graphics command
      c=$(cols)
      data=$(base64 <"$file" | tr -d '\n')
      while [ -n "$data" ]; do
        chunk=${data:0:4096}; data=${data:4096}
        more=0; [ -n "$data" ] && more=1
        if [ "$first" = 1 ]; then
          printf '\033_Ga=T,f=100,c=%d,m=%d;%s%s' "$c" "$more" "$chunk" "$st"; first=0
        else
          printf '\033_Gm=%d;%s%s' "$more" "$chunk" "$st"
        fi
      done
      printf '\n' ;;
    iterm)
      printf '\033]1337;File=inline=1;width=100%%;preserveAspectRatio=1:%s\a\n' "$(base64 <"$file" | tr -d '\n')" ;;
    sixel)
      if have img2sixel; then img2sixel -w 900 "$file" || true
      elif have magick; then magick "$file" -resize 900x sixel:- || true
      else convert "$file" -resize 900x sixel:- || true; fi
      printf '\n' ;;
    viewer)
      if [ "$TTY_OK" = 1 ] && [ "$DRY_RUN" = 0 ] && [ "$NO_OPEN" != 1 ]; then
        if [ "$OS" = macos ]; then open "$file" >/dev/null 2>&1 || true
        else (xdg-open "$file" >/dev/null 2>&1 &) ; fi
        say "${C_DIM}(asked your desktop to show it in an image viewer)${C_RESET}"
      fi ;;
  esac
  say "Picture: $file"
}

# ------------------------------------------------------------------------------------- paths
set_paths() {
  BIN_DIR="$HOME/.local/bin"
  BIN="$BIN_DIR/vxscribe"
  XDG_CONFIG="${XDG_CONFIG_HOME:-$HOME/.config}"
  XDG_DATA="${XDG_DATA_HOME:-$HOME/.local/share}"
  # The daemon's own folders (same rules on Linux and macOS: XDG, falling back under $HOME).
  VX_CONFIG_DIR="$XDG_CONFIG/universal-vxscribe"
  VX_DATA_DIR="$XDG_DATA/universal-vxscribe"
  if [ "$OS" = macos ]; then
    APP_DIR="$HOME/Library/Application Support/VX Scribe"
    PLIST="$HOME/Library/LaunchAgents/com.vxscribe.daemon.plist"
  else
    APP_DIR="$XDG_DATA/vxscribe-app"
    UNIT="$XDG_CONFIG/systemd/user/vxscribe.service"
    DESKTOP_AUTOSTART="$XDG_CONFIG/autostart/vxscribe.desktop"
  fi
  EXT_DIR="$APP_DIR/extension"     # the folder Chrome loads; stays put across updates
  SRC_DIR="$APP_DIR/src"           # checkout used when installing from the web
  NODE_DIR="$APP_DIR/node"         # private Node, only if the system has none new enough
  MANIFEST="$APP_DIR/installed-files.txt"
}

daemon_port() {
  local port=""
  if [ -f "$VX_CONFIG_DIR/config.json" ]; then
    port=$(grep -o '"bind_addr"[[:space:]]*:[[:space:]]*"[^"]*"' "$VX_CONFIG_DIR/config.json" | sed -E 's/.*:([0-9]+)"$/\1/' || true)
  fi
  echo "${port:-47821}"
}

# Prints the daemon's /api/health JSON, or nothing when it is not reachable.
daemon_health() {
  local token_file="$VX_CONFIG_DIR/owner_token"
  [ -r "$token_file" ] || return 0
  curl -fsS --max-time 3 -H "Authorization: Bearer $(cat "$token_file")" \
    "http://127.0.0.1:$(daemon_port)/api/health" 2>/dev/null || true
}

recording_active() {
  local h; h=$(daemon_health)
  case "$h" in *'"recording_active":true'*) return 0 ;; esac
  return 1
}

# ------------------------------------------------------------------------------- dependencies
detect_pkg_manager() {
  if [ "$OS" = macos ]; then PKG=none; return; fi
  if have apt-get; then PKG=apt
  elif have dnf; then PKG=dnf
  elif have pacman; then PKG=pacman
  elif have zypper; then PKG=zypper
  else PKG=unknown; fi
}

pkg_installed() {
  case "$PKG" in
    apt) [ "$(dpkg-query -W -f='${Status}' "$1" 2>/dev/null || true)" = 'install ok installed' ] ;;
    dnf|zypper) rpm -q "$1" >/dev/null 2>&1 ;;
    pacman) pacman -Q "$1" >/dev/null 2>&1 ;;
    *) return 1 ;;
  esac
}

# Package names for one logical need, per package manager.
pkgs_for() {
  case "$PKG:$1" in
    apt:cc) echo build-essential ;;   dnf:cc|zypper:cc) echo gcc gcc-c++ make ;;  pacman:cc) echo base-devel ;;
    *:git) echo git ;;                *:curl) echo curl ;;
    apt:xz) echo xz-utils ;;          *:xz) echo xz ;;
    apt:certs|dnf:certs|zypper:certs|pacman:certs) echo ca-certificates ;;
    apt:libpulse|zypper:libpulse) echo libpulse0 ;;  dnf:libpulse) echo pulseaudio-libs ;;  pacman:libpulse) echo libpulse ;;
    apt:libopus|zypper:libopus) echo libopus0 ;;     dnf:libopus|pacman:libopus) echo opus ;;
    apt:audio-dev) echo pkg-config libasound2-dev libpulse-dev libpipewire-0.3-dev ;;
    dnf:audio-dev) echo pkgconf-pkg-config alsa-lib-devel pulseaudio-libs-devel pipewire-devel ;;
    zypper:audio-dev) echo pkg-config alsa-devel libpulse-devel pipewire-devel ;;
    pacman:audio-dev) echo pkgconf alsa-lib libpulse pipewire ;;
  esac
}

LDCONFIG_CACHE=""
has_lib() {
  # Capture first: grep -q closing the pipe early would fail the pipeline under pipefail.
  if [ -z "$LDCONFIG_CACHE" ]; then
    LDCONFIG_CACHE=$( { ldconfig -p 2>/dev/null || /sbin/ldconfig -p 2>/dev/null || true; } )
  fi
  case "$LDCONFIG_CACHE" in *"$1 "*) return 0 ;; esac
  ls /usr/lib*/"$1" /usr/lib/*/"$1" /lib/*/"$1" >/dev/null 2>&1
}

setup_sudo() {
  if [ "$(id -u)" = 0 ]; then SUDO=""; return; fi
  have sudo || { SUDO="__none__"; return; }
  # Without a terminal sudo cannot ask for a password: use it only if it needs none.
  if [ "$TTY_OK" = 1 ]; then SUDO="sudo"; else SUDO="sudo -n"; fi
}

pkg_install() {
  # pkg_install required|optional pkg...
  local kind=$1; shift
  [ $# -gt 0 ] || return 0
  if [ "$PKG" = unknown ]; then
    [ "$kind" = required ] && die "Unknown Linux package manager. Install these yourself and run again: $*"
    warn "Unknown package manager; skipped optional packages: $*"; return 0
  fi
  if [ "$SUDO" = "__none__" ]; then
    [ "$kind" = required ] && die "These packages are needed and sudo is not available: $*"
    warn "sudo is not available; skipped optional packages: $*"; return 0
  fi
  info "Installing system packages: $*"
  local rc=0
  # $SUDO is deliberately unquoted: empty, "sudo" or "sudo -n".
  # shellcheck disable=SC2086
  case "$PKG" in
    apt)
      run_logged_soft "apt-get update" $SUDO env DEBIAN_FRONTEND=noninteractive apt-get update -y || rc=$?
      [ "$rc" = 0 ] && { run_logged_soft "apt-get install" $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends "$@" || rc=$?; } ;;
    dnf) run_logged_soft "dnf install" $SUDO dnf install -y "$@" || rc=$? ;;
    pacman) run_logged_soft "pacman -S" $SUDO pacman -S --needed --noconfirm "$@" || rc=$? ;;
    zypper) run_logged_soft "zypper install" $SUDO zypper --non-interactive install "$@" || rc=$? ;;
  esac
  if [ "$rc" != 0 ]; then
    if [ "$kind" = required ]; then
      die "Could not install required packages ($*). Install them yourself (sudo needs a password: run the installer in a terminal) and run again."
    fi
    warn "Could not install optional packages ($*); the build does not need them."
    note "Optional audio headers not installed: $* (the vxscribe build loads the audio libraries at run time and does not need them)."
  fi
}

# Like run_logged but returns the exit code instead of stopping the installer.
run_logged_soft() {
  local label=$1; shift
  if [ "$DRY_RUN" = 1 ]; then printf '    %s[dry-run]%s %s\n' "$C_DIM" "$C_RESET" "$*"; return 0; fi
  printf '\n$ %s\n' "$*" >>"$LOG_FILE"
  say "$label ..."
  if [ "$TTY_OK" = 1 ]; then
    # sudo may need to ask for a password on the terminal.
    "$@" </dev/tty >>"$LOG_FILE" 2>&1
  else
    "$@" </dev/null >>"$LOG_FILE" 2>&1
  fi
}

ensure_linux_packages() {
  local need=() optional=() item p
  have cc || have gcc || need+=(cc)
  have git || need+=(git)
  have curl || need+=(curl)
  have xz || need+=(xz)
  has_lib libpulse.so.0 && has_lib libpulse-simple.so.0 || need+=(libpulse)
  has_lib libopus.so.0 || need+=(libopus)
  local req_pkgs=()
  for item in ${need[@]+"${need[@]}"}; do
    for p in $(pkgs_for "$item"); do req_pkgs+=("$p"); done
  done
  # Audio development headers: installed when missing, as asked, though the build doesn't use them
  # (vxscribe opens libpulse/libopus at run time).
  for p in $(pkgs_for audio-dev); do pkg_installed "$p" || optional+=("$p"); done

  if [ ${#req_pkgs[@]} -eq 0 ]; then
    ok "Compiler, git, curl, xz and the audio libraries (libpulse, libopus) are installed"
  else
    pkg_install required "${req_pkgs[@]}"
    [ "$DRY_RUN" = 1 ] || ok "Installed: ${req_pkgs[*]}"
  fi
  if [ ${#optional[@]} -eq 0 ]; then
    ok "Audio development headers are installed"
  elif [ "$SKIP_OPTIONAL_PKGS" = 1 ]; then
    info "Skipped the audio development headers (--no-optional-packages): ${optional[*]}"
  else
    pkg_install optional "${optional[@]}"
  fi
}

ensure_macos_tools() {
  if xcode-select -p >/dev/null 2>&1 && have git && have cc; then
    ok "Xcode Command Line Tools are installed"
    return
  fi
  info "Installing the Xcode Command Line Tools (compiler and git)"
  if [ "$DRY_RUN" = 1 ]; then run softwareupdate -i "Command Line Tools for Xcode-<latest>"; return; fi
  # Headless install through softwareupdate (needs an administrator password once).
  local marker=/tmp/.com.apple.dt.CommandLineTools.installondemand.in-progress label=""
  touch "$marker"
  label=$(softwareupdate -l 2>/dev/null | grep -E '^\s*\* Label: Command Line Tools' | sed 's/^.*Label: //' | sort -V | tail -n 1 || true)
  if [ -n "$label" ] && [ "$TTY_OK" = 1 ]; then
    # shellcheck disable=SC2024  # stdin from the terminal so sudo can ask for the password
    sudo softwareupdate -i "$label" --verbose </dev/tty || true
  fi
  rm -f "$marker"
  if ! xcode-select -p >/dev/null 2>&1; then
    # Fall back to Apple's own dialog and wait for it to finish.
    xcode-select --install >/dev/null 2>&1 || true
    say "Finish the Apple installer window that just opened; this continues by itself."
    local waited=0
    until xcode-select -p >/dev/null 2>&1; do
      sleep 10; waited=$((waited + 10))
      [ "$waited" -lt 3600 ] || die "The Command Line Tools are still not installed after an hour. Run 'xcode-select --install', then run this installer again."
    done
  fi
  ok "Xcode Command Line Tools are installed"
}

rust_minor() { rustc --version 2>/dev/null | sed -E 's/^rustc 1\.([0-9]+).*/\1/' ; }

ensure_rust() {
  # shellcheck disable=SC1091
  [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
  local minor
  minor=$(rust_minor || true)
  if have cargo && [ -n "$minor" ] && [ "$minor" -ge "$MIN_RUST_MINOR" ]; then
    ok "Rust $(rustc --version | cut -d' ' -f2) is installed"
    return
  fi
  if have rustup; then
    run_logged "Updating Rust (rustup update stable)" rustup update stable
    run rustup default stable >/dev/null
  else
    info "Installing Rust with rustup (into ~/.cargo, no administrator rights needed)"
    if [ "$DRY_RUN" = 1 ]; then
      run sh -c "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal"
    else
      # rustup runs its installer from TMPDIR, and some systems mount /tmp noexec: use our own.
      local tmpdir="$APP_DIR/tmp" tmp
      mkdir -p "$tmpdir"
      tmp=$(mktemp "$tmpdir/rustup.XXXXXX")
      curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs -o "$tmp" || die "Could not download rustup from https://sh.rustup.rs"
      run_logged "Installing Rust" env TMPDIR="$tmpdir" sh "$tmp" -y --profile minimal
      rm -f "$tmp"
    fi
    # shellcheck disable=SC1091
    [ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
  fi
  [ "$DRY_RUN" = 1 ] && return
  minor=$(rust_minor || true)
  if [ -z "$minor" ] || [ "$minor" -lt "$MIN_RUST_MINOR" ]; then
    die "Rust 1.$MIN_RUST_MINOR or newer is needed, found: $(rustc --version 2>&1 || echo none)"
  fi
  ok "Rust $(rustc --version | cut -d' ' -f2) is ready"
}

node_major() { node --version 2>/dev/null | sed -E 's/^v([0-9]+).*/\1/'; }

ensure_node() {
  [ -x "$NODE_DIR/bin/node" ] && PATH="$NODE_DIR/bin:$PATH"
  local major
  major=$(node_major || true)
  if [ -n "$major" ] && [ "$major" -ge 18 ] && have npm; then
    ok "Node $(node --version) is installed"
    return
  fi
  local arch os_tag ext name url
  case "$(uname -m)" in
    x86_64|amd64) arch=x64 ;;
    aarch64|arm64) arch=arm64 ;;
    *) die "No Node.js build for this processor ($(uname -m)). Install Node 18 or newer and run again." ;;
  esac
  if [ "$OS" = macos ]; then os_tag=darwin; ext=tar.gz; else os_tag=linux; ext=tar.xz; fi
  name="node-v$NODE_VERSION-$os_tag-$arch"
  url="https://nodejs.org/dist/v$NODE_VERSION"
  info "Installing Node $NODE_VERSION for the extension build (into $NODE_DIR)"
  if [ "$DRY_RUN" = 1 ]; then run curl -fsSLO "$url/$name.$ext"; return; fi
  local tmp; tmp=$(mktemp -d)
  curl -fsSL "$url/$name.$ext" -o "$tmp/$name.$ext" || die "Could not download $url/$name.$ext"
  curl -fsSL "$url/SHASUMS256.txt" -o "$tmp/SHASUMS256.txt" || die "Could not download $url/SHASUMS256.txt"
  local want got
  want=$(grep " $name.$ext\$" "$tmp/SHASUMS256.txt" | cut -d' ' -f1)
  if have sha256sum; then got=$(sha256sum "$tmp/$name.$ext" | cut -d' ' -f1); else got=$(shasum -a 256 "$tmp/$name.$ext" | cut -d' ' -f1); fi
  if [ -z "$want" ] || [ "$want" != "$got" ]; then die "Node download failed its checksum check"; fi
  rm -rf "$NODE_DIR"; mkdir -p "$NODE_DIR"
  tar -xf "$tmp/$name.$ext" -C "$NODE_DIR" --strip-components 1 || die "Could not unpack Node"
  rm -rf "$tmp"
  PATH="$NODE_DIR/bin:$PATH"
  ok "Node $(node --version) is ready"
}

# ----------------------------------------------------------------------------------- source
find_local_checkout() {
  local src="${BASH_SOURCE[0]:-}" dir
  [ -n "$src" ] && [ -f "$src" ] || return 1
  dir=$(cd "$(dirname "$src")" && pwd)
  [ -f "$dir/Cargo.toml" ] && [ -f "$dir/extension/manifest.json" ] && [ -d "$dir/crates/vx-app" ] || return 1
  echo "$dir"
}

repo_from_base() {
  # https://raw.githubusercontent.com/<owner>/<repo>/<ref>[/...] -> "<git url> <ref>"
  case "$VX_INSTALL_BASE" in
    https://raw.githubusercontent.com/*/*/*)
      local rest owner repo ref
      rest=${VX_INSTALL_BASE#https://raw.githubusercontent.com/}
      owner=${rest%%/*}; rest=${rest#*/}
      repo=${rest%%/*}; rest=${rest#*/}
      ref=${rest%%/*}
      echo "https://github.com/$owner/$repo.git $ref" ;;
  esac
}

get_source() {
  if SRC=$(find_local_checkout); then
    ok "Building from this checkout: $SRC"
    return
  fi
  local url="${VX_REPO_URL:-}" ref="${VX_REF:-}" derived
  if [ -z "$url" ]; then
    derived=$(repo_from_base || true)
    if [ -n "$derived" ]; then url=${derived% *}; [ -n "$ref" ] || ref=${derived#* }; fi
  fi
  [ -n "$ref" ] || ref=main
  [ -n "$url" ] || die "This installer is not hosted yet, so it does not know where the VX Scribe source is. Set VX_REPO_URL to the repository's git URL (and VX_REF to a branch), or run 'bash install.sh' from a checkout."
  SRC="$SRC_DIR"
  if [ -d "$SRC_DIR/.git" ]; then
    run_logged "Updating the source ($ref)" git -C "$SRC_DIR" fetch --depth 1 origin "$ref"
    run git -C "$SRC_DIR" checkout -q -f FETCH_HEAD
  else
    run mkdir -p "$APP_DIR"
    run_logged "Downloading the source ($url, $ref)" git clone --depth 1 --branch "$ref" "$url" "$SRC_DIR"
  fi
  ok "Source ready: $SRC_DIR"
}

# ------------------------------------------------------------------------- Google sign-in build
binary_has_google() { [ -f "$1" ] && grep -aq 'apps.googleusercontent.com' "$1"; }

setup_google_build_env() {
  if [ -n "${VXSCRIBE_GOOGLE_CLIENT_ID:-}" ] && [ -n "${VXSCRIBE_GOOGLE_CLIENT_SECRET:-}" ]; then
    GOOGLE_MODE=builtin
  elif [ -n "${VX_BUILD_ENV_FILE:-}" ]; then
    [ -r "$VX_BUILD_ENV_FILE" ] || die "VX_BUILD_ENV_FILE is set but cannot be read: $VX_BUILD_ENV_FILE"
    local name value
    for name in VXSCRIBE_GOOGLE_CLIENT_ID VXSCRIBE_GOOGLE_CLIENT_SECRET; do
      value=$(grep -E "^[[:space:]]*(export[[:space:]]+)?$name=" "$VX_BUILD_ENV_FILE" | tail -n 1 | sed -E "s/^[^=]*=//; s/^[\"']//; s/[\"'][[:space:]]*\$//" || true)
      [ -n "$value" ] || die "$VX_BUILD_ENV_FILE has no $name= line"
      export "$name=$value"
    done
    GOOGLE_MODE=builtin
  else
    GOOGLE_MODE=none
  fi
  if [ "$GOOGLE_MODE" = none ]; then
    if binary_has_google "$BIN" && [ "$ALLOW_NO_GOOGLE" != 1 ]; then
      die "The installed $BIN has a built-in Google sign-in app, and this build would not (VXSCRIBE_GOOGLE_CLIENT_ID / VXSCRIBE_GOOGLE_CLIENT_SECRET are not set). Export both, or point VX_BUILD_ENV_FILE at a file that has them, or pass --allow-no-google."
    fi
    export VXSCRIBE_ALLOW_NO_GOOGLE=1
    info "Building without a built-in Google sign-in app (Connect Google asks for one in Settings › Sign-in apps)"
    note "This build has no built-in Google sign-in app. Add one in Settings › Sign-in apps, or rebuild with VXSCRIBE_GOOGLE_CLIENT_ID and VXSCRIBE_GOOGLE_CLIENT_SECRET set."
  else
    info "Building with the built-in Google sign-in app (values come from the environment, never printed)"
  fi
}

# ------------------------------------------------------------------------------- install steps
record_file() { [ "$DRY_RUN" = 1 ] || printf '%s\n' "$1" >>"$MANIFEST.new"; }

wait_for_idle_daemon() {
  [ "$DRY_RUN" = 1 ] && { say "(dry-run) would wait here for a running recording to end"; return; }
  recording_active || return 0
  if [ "$RESTART_NOW" = 1 ]; then
    warn "A recording is running; restarting anyway (--restart-now). The daemon finishes it when it starts again."
    return
  fi
  local deadline=$((SECONDS + WAIT_MIN * 60)) start=$SECONDS
  info "A recording is running. The daemon is restarted only after it ends (waiting up to $WAIT_MIN min; --restart-now skips this)."
  while recording_active; do
    [ "$SECONDS" -lt "$deadline" ] || die "A recording is still running after $WAIT_MIN minutes. Nothing was replaced. Run the installer again when it has ended, or pass --restart-now."
    if [ -t 1 ]; then printf '\r\033[K  … waiting for the recording to end (%d min)' $(((SECONDS - start) / 60)); fi
    sleep 15
  done
  [ -t 1 ] && printf '\r\033[K'
  ok "The recording ended"
}

install_binary() {
  local built=$1
  run mkdir -p "$BIN_DIR"
  if [ -f "$BIN" ] && [ "$DRY_RUN" = 0 ]; then
    cp -p "$BIN" "$BIN.prev"
    info "Kept the previous daemon as $BIN.prev"
  fi
  # Rename into place: the running daemon keeps its old file until it restarts.
  run install -m 0755 "$built" "$BIN_DIR/.vxscribe.new.$$"
  run mv -f "$BIN_DIR/.vxscribe.new.$$" "$BIN"
  record_file "$BIN"
  record_file "$BIN.prev"
  ok "Installed $BIN"
  case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) note "$BIN_DIR is not on your PATH. Add  export PATH=\"\$HOME/.local/bin:\$PATH\"  to your shell profile to run vxscribe by name." ;;
  esac
}

wait_healthy() {
  local i
  for i in $(seq 1 40); do
    if curl -fsS --max-time 2 -o /dev/null "http://127.0.0.1:$(daemon_port)/" 2>/dev/null; then return 0; fi
    sleep 0.5
  done
  return 1
}

rollback() {
  local why=$1
  if [ -f "$BIN.prev" ]; then
    warn "$why. Putting the previous daemon back."
    mv -f "$BIN.prev" "$BIN"
    start_service restart || true
    die "$why. The previous daemon is back in place. See the daemon log: $(service_log_hint)"
  fi
  die "$why. See the daemon log: $(service_log_hint)"
}

service_log_hint() {
  if [ "$OS" = macos ]; then echo "$HOME/Library/Logs/vxscribe.log"
  elif [ -f "$DESKTOP_AUTOSTART" ] && ! systemd_user_ok; then echo "$APP_DIR/vxscribe.log"
  else echo "journalctl --user -u vxscribe"; fi
}

systemd_user_ok() { have systemctl && systemctl --user show-environment >/dev/null 2>&1; }

start_service() {
  case "$OS" in
    macos)
      run launchctl bootout "gui/$(id -u)/com.vxscribe.daemon" 2>/dev/null || true
      run launchctl bootstrap "gui/$(id -u)" "$PLIST"
      run launchctl kickstart -k "gui/$(id -u)/com.vxscribe.daemon" ;;
    *)
      if systemd_user_ok; then
        run systemctl --user restart vxscribe.service
      else
        if [ "$DRY_RUN" = 0 ]; then pkill -u "$(id -u)" -f "^$BIN serve" 2>/dev/null || true; sleep 1; fi
        if [ "$DRY_RUN" = 1 ]; then run nohup "$BIN" serve
        else nohup "$BIN" serve >>"$APP_DIR/vxscribe.log" 2>&1 </dev/null & fi
      fi ;;
  esac
}

setup_autostart_linux() {
  if systemd_user_ok || { [ "$DRY_RUN" = 1 ] && [ "$FORCE_OS" = linux ]; }; then
    # The daemon writes its own unit, pointing at the binary that runs this command.
    run "$BIN" install-systemd | sed 's/^/    /'
    record_file "$UNIT"
    run systemctl --user daemon-reload
    run systemctl --user enable --quiet vxscribe.service
    ok "systemd user service vxscribe.service is enabled (starts at login)"
  else
    run mkdir -p "$(dirname "$DESKTOP_AUTOSTART")"
    if [ "$DRY_RUN" = 0 ]; then
      cat >"$DESKTOP_AUTOSTART" <<EOF
[Desktop Entry]
Type=Application
Name=VX Scribe
Comment=VX Scribe daemon
Exec="$BIN" serve
X-GNOME-Autostart-enabled=true
NoDisplay=true
EOF
    fi
    record_file "$DESKTOP_AUTOSTART"
    ok "No systemd user session here: added a login autostart entry ($DESKTOP_AUTOSTART)"
  fi
}

setup_autostart_macos() {
  run mkdir -p "$(dirname "$PLIST")" "$HOME/Library/Logs"
  if [ "$DRY_RUN" = 0 ]; then
    cat >"$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.vxscribe.daemon</string>
  <key>ProgramArguments</key>
  <array><string>$BIN</string><string>serve</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardOutPath</key><string>$HOME/Library/Logs/vxscribe.log</string>
  <key>StandardErrorPath</key><string>$HOME/Library/Logs/vxscribe.log</string>
</dict>
</plist>
EOF
  else
    run write "$PLIST"
  fi
  record_file "$PLIST"
  ok "launchd agent com.vxscribe.daemon is installed (starts at login)"
}

native_host_dirs_macos() {
  local base="$HOME/Library/Application Support"
  printf '%s\n' "$base/Google/Chrome/NativeMessagingHosts" "$base/Google/Chrome Beta/NativeMessagingHosts" \
    "$base/Chromium/NativeMessagingHosts" "$base/BraveSoftware/Brave-Browser/NativeMessagingHosts"
}

register_native_host() {
  local out path dirs=()
  if [ "$OS" = macos ]; then
    while IFS= read -r path; do dirs+=("$path"); done < <(native_host_dirs_macos)
  fi
  [ -n "${VX_CHROME_USER_DATA_DIR:-}" ] && dirs+=("$VX_CHROME_USER_DATA_DIR/NativeMessagingHosts")
  if [ "$DRY_RUN" = 1 ]; then
    [ "$OS" = macos ] || run "$BIN" install-extension-host
    for path in ${dirs[@]+"${dirs[@]}"}; do run "$BIN" install-extension-host --dir "$path"; done
    return
  fi
  out=""
  # Linux: the daemon knows the Chrome, Chromium and Brave folders itself.
  [ "$OS" = macos ] || out=$("$BIN" install-extension-host) || die "vxscribe install-extension-host failed"
  for path in ${dirs[@]+"${dirs[@]}"}; do
    out="$out"$'\n'"$("$BIN" install-extension-host --dir "$path")" || die "vxscribe install-extension-host --dir $path failed"
  done
  while IFS= read -r path; do
    case "$path" in "Installed extension host manifest at "*) record_file "${path#Installed extension host manifest at }" ;; esac
  done <<<"$out"
  record_file "$VX_CONFIG_DIR/native-host/vxscribe-extension-host"
  ok "Chrome pairing helper registered for Chrome, Chromium and Brave (extension $EXTENSION_ID)"
}

# ---------------------------------------------------------------------------- browser profiles
# Chrome loads an extension that is not from the Chrome Web Store only when the user clicks
# Load unpacked on chrome://extensions (Chrome 137+ ignores --load-extension, and a DevTools load
# is gone at the next start). So for each profile picked here the installer registers the
# pairing helper, opens a window in that profile (chrome://extensions itself, with Developer
# mode turned on, when the browser already has a DevTools port for it; Chrome ignores
# chrome:// addresses on its command line), puts the folder path on the clipboard, and then
# reads the profile's Preferences (read-only) until VX Scribe shows up there or the user skips.

copy_to_clipboard() {
  local text=$1
  [ "$DRY_RUN" = 1 ] && { run copy-to-clipboard "$text"; return 0; }
  if [ "$OS" = macos ] && have pbcopy; then printf '%s' "$text" | pbcopy && return 0; fi
  if [ -n "${WAYLAND_DISPLAY:-}" ] && have wl-copy; then printf '%s' "$text" | wl-copy 2>/dev/null && return 0; fi
  if [ -n "${DISPLAY:-}" ] && have xclip; then printf '%s' "$text" | xclip -selection clipboard 2>/dev/null && return 0; fi
  if [ -n "${DISPLAY:-}" ] && have xsel; then printf '%s' "$text" | xsel --clipboard --input 2>/dev/null && return 0; fi
  return 1
}

profiles_tool() { printf '%s\n' "$SRC/installer/tools/browser-profiles.mjs"; }

# Browser windows are opened only with someone there to click: not with --no-browser, not with
# VX_INSTALL_NO_OPEN=1, not unattended (which sets NO_OPEN), never in --dry-run.
browser_windows_ok() { [ "$OPEN_BROWSER" = 1 ] && [ "$NO_OPEN" != 1 ] && [ "$DRY_RUN" = 0 ]; }

# parse_profile_choice <answer> <count>: the picked row numbers, one per line.
# "all" (or nothing), "none", or numbers and ranges: "1,3", "2-5", "1 4 6".
parse_profile_choice() {
  local answer total part a b i
  answer=$(printf '%s' "$1" | tr '[:upper:],' '[:lower:] ')
  total=$2
  case "$answer" in
    ""|all) [ "$total" -gt 0 ] && seq 1 "$total"; return 0 ;;
    none|skip) return 0 ;;
  esac
  local picked=()
  for part in $answer; do
    case "$part" in *-*) a=${part%%-*}; b=${part#*-} ;; *) a=$part; b=$part ;; esac
    case "$a" in ''|*[!0-9]*) return 1 ;; esac
    case "$b" in ''|*[!0-9]*) return 1 ;; esac
    [ "$a" -ge 1 ] && [ "$a" -le "$b" ] && [ "$b" -le "$total" ] || return 1
    for i in $(seq "$a" "$b"); do picked+=("$i"); done
  done
  [ ${#picked[@]} -gt 0 ] || return 1
  printf '%s\n' "${picked[@]}" | sort -n -u
}

# Fields of one `browser-profiles.mjs list --tsv` row.
row_fields() {
  IFS=$'\t' read -r P_N P_BROWSER P_SANDBOX P_DIR P_PROFILE P_NAME P_ACCOUNT P_VX P_RUNNING P_PORT P_EXT P_VXDIR <<<"$1"
}

print_profile_table() {
  local row signed state
  say "Browser profiles on this computer:"
  line ""
  for row in "${PROFILE_ROWS[@]}"; do
    row_fields "$row"
    signed=$P_ACCOUNT; [ "$signed" = - ] && signed="not signed in"
    case "$P_VX" in
      enabled) state="${C_GREEN}VX loaded${C_RESET}" ;;
      enabled-other-folder) state="${C_GREEN}VX loaded${C_RESET} (from $P_VXDIR)" ;;
      disabled*) state="${C_YELLOW}VX switched off${C_RESET}" ;;
      session*) state="${C_YELLOW}VX for this session only${C_RESET}" ;;
      *) state="VX not loaded" ;;
    esac
    [ "$P_RUNNING" = running ] && state="$state, running"
    [ "$P_PORT" != - ] && state="$state (DevTools port $P_PORT)"
    printf '  %3s. %s%s%s · %s [%s] · %s · %s\n' "$P_N" "$C_BOLD" "$P_BROWSER" "$C_RESET" "$P_NAME" "$P_PROFILE" "$signed" "$state"
    printf '       %s%s%s\n' "$C_DIM" "$P_DIR" "$C_RESET"
  done
  line ""
}

choose_profiles() {
  local total=$1 answer=$PROFILES_ARG reply
  if [ -z "$answer" ]; then
    if [ "$TTY_OK" = 1 ]; then
      while :; do
        printf '  %sLoad VX Scribe in which profiles?%s numbers (1,3 or 2-5), all, or none [all]: ' "$C_BOLD" "$C_RESET"
        reply=""; IFS= read -r reply </dev/tty || reply=all
        if PICKS=$(parse_profile_choice "$reply" "$total"); then return 0; fi
        warn "Type numbers from 1 to $total (like 1,3 or 2-5), all, or none."
      done
    fi
    answer=all
  fi
  PICKS=$(parse_profile_choice "$answer" "$total") || die "--profiles $answer: use all, none, or numbers from 1 to $total (like 1,3 or 2-5)"
}

copy_extension_into_sandbox() {
  # A snap or flatpak browser cannot read ~/.local: it loads its own copy, refreshed on every run.
  local target=$1
  case " $SANDBOX_COPIES " in *" $target "*) return 0 ;; esac
  SANDBOX_COPIES="$SANDBOX_COPIES $target"
  if [ "$DRY_RUN" = 1 ]; then run cp -R "$EXT_DIR/." "$target/"; return 0; fi
  mkdir -p "$target"
  find "$target" -mindepth 1 -maxdepth 1 -exec rm -rf {} +
  cp -R "$EXT_DIR/." "$target/"
  [ -f "$target/manifest.json" ] || die "Could not copy the extension to $target"
  ok "Copied the extension where the sandboxed browser can read it: $target"
}

register_host_in() {
  local dir=$1
  case " $HOST_DIRS_DONE " in *" $dir "*) return 0 ;; esac
  HOST_DIRS_DONE="$HOST_DIRS_DONE $dir"
  if [ "$DRY_RUN" = 1 ]; then run "$BIN" install-extension-host --dir "$dir/NativeMessagingHosts"; return 0; fi
  "$BIN" install-extension-host --dir "$dir/NativeMessagingHosts" >/dev/null || die "vxscribe install-extension-host --dir $dir/NativeMessagingHosts failed"
  record_file "$dir/NativeMessagingHosts/com.vxscribe.daemon.json"
  ok "Pairing helper registered in $dir"
}

show_load_unpacked_pictures() {
  [ "$PICTURES_SHOWN" = 1 ] && return 0
  PICTURES_SHOWN=1
  local assets="$SRC/installer/assets"
  line ""
  say "In each profile, on chrome://extensions:"
  say "${C_BOLD}1. Developer mode on${C_RESET} (the switch at the top right; done for you when the browser has a DevTools port)"
  show_image "$assets/01-developer-mode.png"
  pause "Press Enter for the next picture"
  say "${C_BOLD}2. Click Load unpacked${C_RESET} and choose the folder the wizard names (it is on your clipboard)"
  show_image "$assets/02-load-unpacked.png"
  line ""
}

# Guide one profile until VX Scribe is loaded there, or the user skips it.
setup_profile() {
  local row=$1 tool label extdir rc reply msg paste_keys
  tool=$(profiles_tool)
  row_fields "$row"
  label="$P_BROWSER · $P_NAME [$P_PROFILE]"
  extdir=$P_EXT
  if [ "$OS" = macos ]; then paste_keys="press Cmd+Shift+G, then Cmd+V, then Return"
  else paste_keys="press Ctrl+L, then Ctrl+V, then Enter"; fi
  line ""
  printf '  %s%s%s\n' "$C_BOLD" "$label" "$C_RESET"
  printf '  %s%s%s\n' "$C_DIM" "$P_DIR" "$C_RESET"

  register_host_in "$P_DIR"
  if [ "$P_SANDBOX" != none ]; then
    copy_extension_into_sandbox "$extdir"
    warn "Pairing may not work in this $P_SANDBOX browser: its sandbox may not let it start the vxscribe pairing helper. If the extension cannot pair, paste the owner token from $VX_CONFIG_DIR/owner_token into its Options page."
    note "$label: pairing may not work in a $P_SANDBOX browser (sandbox). Its extension copy is $extdir."
  fi

  case "$P_VX" in
    enabled)
      ok "VX Scribe is already loaded here"
      PROFILE_RESULTS="${PROFILE_RESULTS}  ✓ $label: already loaded"$'\n'; return 0 ;;
    enabled-other-folder)
      ok "VX Scribe is already loaded here (from $P_VXDIR)"
      say "Updates go to $extdir: to get them, Remove VX Scribe on chrome://extensions and Load unpacked that folder."
      PROFILE_RESULTS="${PROFILE_RESULTS}  ✓ $label: already loaded (from $P_VXDIR)"$'\n'; return 0 ;;
  esac

  show_load_unpacked_pictures
  case "$P_VX" in
    disabled*) say "VX Scribe is loaded here but switched off: switch it on in the list on chrome://extensions." ;;
    session*) say "VX Scribe is loaded here for this browser session only (by DevTools). Click Load unpacked to keep it." ;;
  esac
  if browser_windows_ok; then
    node "$tool" open --dir "$P_DIR" --profile "$P_PROFILE" 2>&1 | sed 's/^/    /' || true
    if copy_to_clipboard "$extdir"; then ok "The folder path is on your clipboard"; fi
  elif [ "$DRY_RUN" = 1 ]; then
    node "$tool" open --dry-run --dir "$P_DIR" --profile "$P_PROFILE" 2>&1 | sed 's/^/    [dry-run] /' || true
  else
    say "Open this profile yourself (nothing was opened: --no-browser, VX_INSTALL_NO_OPEN=1 or no terminal)."
  fi
  say "In this profile's window go to ${C_BOLD}chrome://extensions${C_RESET} (type it in the address bar), turn on"
  say "Developer mode, click ${C_BOLD}Load unpacked${C_RESET}, and in the folder picker $paste_keys:"
  say "    ${C_BOLD}$extdir${C_RESET}"

  if [ "$DRY_RUN" = 1 ]; then
    PROFILE_RESULTS="${PROFILE_RESULTS}  - $label: (dry-run)"$'\n'; return 0
  fi
  if [ "$TTY_OK" != 1 ]; then
    rc=0; msg=$(node "$tool" check --dir "$P_DIR" --profile "$P_PROFILE" --ext "$extdir") || rc=$?
    if [ "$rc" = 0 ]; then ok "$msg"; PROFILE_RESULTS="${PROFILE_RESULTS}  ✓ $label: loaded"$'\n'
    else
      info "$msg"
      PROFILE_RESULTS="${PROFILE_RESULTS}  - $label: not loaded yet"$'\n'
      note "$label ($P_DIR): not loaded yet. chrome://extensions › Developer mode › Load unpacked › $extdir"
    fi
    return 0
  fi
  while :; do
    printf '\n  %sPress Enter when VX Scribe shows in the list%s (or type s and Enter to skip this profile): ' "$C_BOLD" "$C_RESET"
    reply=""; IFS= read -r reply </dev/tty || reply=s
    case "$reply" in
      s|S|skip)
        info "Skipped. Later: chrome://extensions in this profile › Developer mode › Load unpacked › $extdir"
        PROFILE_RESULTS="${PROFILE_RESULTS}  - $label: skipped"$'\n'
        note "$label ($P_DIR): skipped. chrome://extensions › Developer mode › Load unpacked › $extdir"
        return 0 ;;
    esac
    say "Checking the profile (Chrome saves it within a few seconds) ..."
    rc=0; msg=$(node "$tool" check --dir "$P_DIR" --profile "$P_PROFILE" --ext "$extdir" --wait 15) || rc=$?
    if [ "$rc" = 0 ]; then
      ok "$msg"
      PROFILE_RESULTS="${PROFILE_RESULTS}  ✓ $label: loaded"$'\n'
      return 0
    fi
    warn "$msg"
    say "Make sure you are in the window for ${C_BOLD}$P_NAME${C_RESET}, then Load unpacked $extdir."
  done
}

browser_profiles_step() {
  local tool out l n total
  tool=$(profiles_tool)
  PROFILE_ROWS=(); PROFILE_RESULTS=""; HOST_DIRS_DONE=""; SANDBOX_COPIES=""; PICTURES_SHOWN=0; PICKS=""
  # A dry-run from the web has no source checkout (the clone is only printed), so no tool either.
  if [ "$DRY_RUN" = 1 ] && { ! have node || [ -n "$FORCE_OS" ] || [ ! -f "$tool" ]; }; then
    say "(dry-run) would list every Chrome, Chromium, Brave, Edge and Vivaldi profile here, register the"
    say "pairing helper in the ones you pick, and walk you through Load unpacked in each."
    return 0
  fi
  have node || die "Node is needed to list the browser profiles (it is installed in step 1; run the installer again)"
  [ -f "$tool" ] || die "Missing $tool"
  out=$(node "$tool" list --tsv --ext "$EXT_DIR" ${VX_CHROME_USER_DATA_DIR:+--dir "$VX_CHROME_USER_DATA_DIR"}) \
    || die "Could not list the browser profiles ($tool)"
  while IFS= read -r l; do [ -n "$l" ] && PROFILE_ROWS+=("$l"); done <<<"$out"
  total=${#PROFILE_ROWS[@]}
  if [ "$total" = 0 ]; then
    warn "No Chrome, Chromium, Brave, Edge or Vivaldi profile was found on this computer."
    say "Open your browser once, then run this installer again; or load $EXT_DIR yourself:"
    say "chrome://extensions › Developer mode › Load unpacked."
    note "No browser profile was found, so VX Scribe was not loaded in a browser."
    return 0
  fi
  print_profile_table
  choose_profiles "$total"
  if [ -z "$PICKS" ]; then
    info "No profile picked. Later: chrome://extensions › Developer mode › Load unpacked › $EXT_DIR"
    return 0
  fi
  for n in $PICKS; do setup_profile "${PROFILE_ROWS[$((n - 1))]}"; done
  line ""
  say "${C_BOLD}Profiles${C_RESET}"
  printf '%s' "$PROFILE_RESULTS"
  line ""
  say "Pin VX Scribe from the puzzle-piece menu and click it. Leave Developer mode on: with it off,"
  say "Chrome's Safety Check calls VX Scribe \"may be unsafe\" (it says that of every extension that"
  say "is not from the Chrome Web Store); keep it, do not click Remove."
}

# -------------------------------------------------------------------------------- the wizard
welcome() {
  rule
  printf '%s  VX Scribe installer%s  %s(%s)%s\n' "$C_BOLD" "$C_RESET" "$C_DIM" "$([ "$OS" = macos ] && echo macOS || echo Linux)" "$C_RESET"
  rule
  cat <<EOF

  This sets up VX Scribe, the botless meeting scribe, in $TOTAL_STEPS steps:
    1. tools: Rust, Node, a C compiler and the audio libraries (only what is missing)
    2. the source code
    3. build the vxscribe daemon        4. build the Chrome extension
    5. install vxscribe to ~/.local/bin  6. start it now and at every login
    7. pair Chrome with the daemon      8. load the extension in your browser profiles

  ${C_BOLD}Before you start, about Chrome:${C_RESET}
  At the end the installer lists every Chrome, Chromium, Brave, Edge and Vivaldi
  profile on this computer, and you pick the ones to use VX Scribe in. For each
  one it opens a window in that profile. There you go to chrome://extensions, turn
  on ${C_BOLD}Developer mode${C_RESET} and click ${C_BOLD}Load unpacked${C_RESET}; the folder path is on your
  clipboard. Chrome does not let any script do this click for you (its rule for
  extensions that are not from the Chrome Web Store). The installer then checks
  that the profile has VX Scribe before it moves on, or you skip that profile.

  Your Deepgram API key is asked for later, by the extension's first-run screen,
  not by this installer.

  Building takes a few minutes the first time. Your recordings are never touched.
EOF
  [ "$DRY_RUN" = 1 ] && printf '\n  %sDRY RUN: nothing will be changed.%s\n' "$C_YELLOW" "$C_RESET"
  pause "Press Enter to start (Ctrl+C to cancel)"
}

finish() {
  local health deepgram open_cmd
  open_cmd="vxscribe open"
  case ":$PATH:" in *":$BIN_DIR:"*) ;; *) open_cmd="$BIN open" ;; esac
  line ""
  rule
  printf '%s  VX Scribe is installed%s   %s%s%s\n' "$C_BOLD$C_GREEN" "$C_RESET" "$C_DIM" "$(progress_bar "$TOTAL_STEPS")" "$C_RESET"
  rule
  health=$(daemon_health)
  deepgram=""
  case "$health" in
    *'"deepgram_key_ready":true'*) deepgram="(The daemon already found a Deepgram key on this computer.)" ;;
  esac
  cat <<EOF

  Daemon       $BIN  (running, starts at login)
  Dashboard    run: $open_cmd   (opens http://127.0.0.1:$(daemon_port) signed in)
  Extension    $EXT_DIR
  Recordings   $VX_DATA_DIR/recordings
  Meetings     $VX_DATA_DIR/meetings  (transcripts and notes)
  Settings     $VX_CONFIG_DIR
  Install log  $LOG_FILE

  ${C_BOLD}Next:${C_RESET} click the VX Scribe icon in Chrome. Its first-run screen asks for
  your Deepgram API key; this installer does not ask for it. $deepgram

  Transcripts need only the Deepgram key. Meeting notes and the Think out loud
  write-up also need a notes model key (OpenRouter by default): add it in the
  dashboard, Settings › Providers. Until then each recording keeps its
  transcript and waits for the notes, which are made once the key is saved.

  Update: run this installer again.
  Uninstall (keeps your recordings; add  -s -- --purge  to delete them too):
    curl -fsSL $VX_INSTALL_BASE/uninstall.sh | bash
EOF
  if [ -n "$SUMMARY_NOTES" ]; then
    line ""
    say "${C_BOLD}Notes${C_RESET}"
    printf '%s' "$SUMMARY_NOTES"
  fi
  line ""
}

parse_args() {
  while [ $# -gt 0 ]; do
    case "$1" in
      -y|--yes) ASSUME_YES=1 ;;
      --dry-run) DRY_RUN=1 ;;
      --os) shift; FORCE_OS=${1:-} ;;
      --os=*) FORCE_OS=${1#--os=} ;;
      --no-browser) OPEN_BROWSER=0 ;;
      --profiles) shift; PROFILES_ARG=${1:-}; [ -n "$PROFILES_ARG" ] || die "--profiles needs all, none or a list like 1,3" ;;
      --profiles=*) PROFILES_ARG=${1#--profiles=}; [ -n "$PROFILES_ARG" ] || die "--profiles needs all, none or a list like 1,3" ;;
      --restart-now) RESTART_NOW=1 ;;
      --allow-no-google) ALLOW_NO_GOOGLE=1 ;;
      --no-optional-packages) SKIP_OPTIONAL_PKGS=1 ;;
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
    *) die "This installer is for Linux and macOS. On Windows use install.ps1." ;;
  esac
  if [ -n "$FORCE_OS" ]; then
    [ "$DRY_RUN" = 1 ] || die "--os only works together with --dry-run"
    case "$FORCE_OS" in linux|macos) OS=$FORCE_OS ;; *) die "--os must be linux or macos" ;; esac
  fi
  if [ "$(id -u)" = 0 ] && [ "${VX_ALLOW_ROOT:-0}" != 1 ]; then
    die "Run this as your normal user, not root. It asks for sudo itself, only to install system packages."
  fi
  # Interactive only with a real terminal to read Enter from (stdin is the script under curl | bash).
  if [ "$ASSUME_YES" = 0 ] && { exec 3</dev/tty; } 2>/dev/null; then
    exec 3<&-
    TTY_OK=1
  fi
  # Unattended: nobody is there to close a viewer or file manager window.
  [ "$TTY_OK" = 1 ] || NO_OPEN=1
  set_paths
  if [ "$DRY_RUN" = 1 ]; then
    LOG_FILE=$(mktemp)
  else
    mkdir -p "$APP_DIR/logs"
    LOG_FILE="$APP_DIR/logs/install-$(date +%Y%m%d-%H%M%S).log"
    : >"$LOG_FILE"
  fi

  welcome

  step "Tools: Rust, Node, compiler, audio libraries"
  setup_sudo
  if [ "$OS" = macos ]; then
    ensure_macos_tools
    note "macOS: the daemon's own desktop recording uses PulseAudio/PipeWire, which macOS does not have; record through the Chrome extension."
  else
    detect_pkg_manager
    ensure_linux_packages
  fi
  ensure_rust
  ensure_node
  setup_google_build_env

  step "Source code"
  get_source

  step "Build the vxscribe daemon"
  run_logged "cargo build --release -p vx-app" sh -c "cd \"\$1\" && cargo build --release --locked -p vx-app" _ "$SRC"
  local built="${CARGO_TARGET_DIR:-$SRC/target}/release/vxscribe"
  if [ "$DRY_RUN" = 0 ]; then
    [ -x "$built" ] || die "The build finished but $built is missing"
    "$built" --version >/dev/null 2>&1 || die "The new vxscribe binary does not run: $built"
    ok "Built $("$built" --version)"
  fi

  step "Build the Chrome extension"
  run_logged "npm run build (extension)" sh -c "cd \"\$1/extension\" && npm run build" _ "$SRC"
  if [ "$DRY_RUN" = 0 ]; then
    [ -f "$SRC/extension/dist/manifest.json" ] || die "The extension build did not produce extension/dist/manifest.json"
    mkdir -p "$EXT_DIR"
    # Same folder every time, so Chrome keeps finding it; its Reload button picks up updates.
    find "$EXT_DIR" -mindepth 1 -maxdepth 1 -exec rm -rf {} +
    cp -R "$SRC/extension/dist/." "$EXT_DIR/"
    [ -f "$EXT_DIR/manifest.json" ] || die "Could not copy the extension to $EXT_DIR"
  else
    run cp -R "$SRC/extension/dist/." "$EXT_DIR/"
  fi
  ok "Extension ready to load: $EXT_DIR"

  step "Install vxscribe to ~/.local/bin"
  [ "$DRY_RUN" = 1 ] || : >"$MANIFEST.new"
  record_file "$EXT_DIR"
  wait_for_idle_daemon
  install_binary "$built"

  step "Start VX Scribe now and at every login"
  if [ "$OS" = macos ]; then setup_autostart_macos; else setup_autostart_linux; fi
  start_service
  if [ "$DRY_RUN" = 0 ]; then
    wait_healthy || rollback "The new daemon did not start"
    sleep 2
    wait_healthy || rollback "The new daemon stopped right after starting"
    ok "The daemon is running on http://127.0.0.1:$(daemon_port)"
  fi

  step "Pair Chrome with the daemon"
  register_native_host
  if [ "$DRY_RUN" = 0 ]; then
    mv -f "$MANIFEST.new" "$MANIFEST"
  fi

  step "Load the extension in your browser profiles"
  browser_profiles_step

  finish
  [ "$DRY_RUN" = 1 ] && rm -f "$LOG_FILE"
  return 0
}

# Sourced (by the installer tests): define the functions only.
if (return 0 2>/dev/null); then return 0; fi
main "$@"

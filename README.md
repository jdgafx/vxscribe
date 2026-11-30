# VX Scribe

VX Scribe (full name Universal VX Scribe, short for Universal Voice Transcribe) is a botless meeting scribe. It never joins your call. A small local program, the
`vxscribe` daemon, keeps your recordings and transcripts on your computer. A Chrome extension
records the meeting tab and your microphone and streams them through the daemon to Deepgram
for a live transcript.

VX Scribe is not in the Chrome Web Store. The installer below builds it on your computer, lists
your browser profiles, and walks you through loading it into the ones you pick. Loading it takes
two clicks per profile.

The install scripts are served from `https://raw.githubusercontent.com/jdgafx/vxscribe/main`. The installer clones
`https://github.com/jdgafx/vxscribe.git` at `main` and builds it. To install from a fork, set
`VX_INSTALL_BASE` to `https://raw.githubusercontent.com/<owner>/<repo>/<branch>` (any other host:
also set `VX_REPO_URL` to the git URL).

## Install

### Linux and macOS

```sh
curl -fsSL https://raw.githubusercontent.com/jdgafx/vxscribe/main/install.sh | bash
```

A fresh Ubuntu or Debian may not have `curl` (the line above then only prints
`curl: command not found`). Install it first with `sudo apt install curl`, or use `wget`:

```sh
wget -qO- https://raw.githubusercontent.com/jdgafx/vxscribe/main/install.sh | bash
```

### Windows 10 and 11 (PowerShell)

```powershell
irm https://raw.githubusercontent.com/jdgafx/vxscribe/main/install.ps1 | iex
```

Or with curl:

```powershell
curl.exe -fsSL https://raw.githubusercontent.com/jdgafx/vxscribe/main/install.ps1 -o "$env:TEMP\vx-install.ps1"; powershell -ExecutionPolicy Bypass -File "$env:TEMP\vx-install.ps1"
```

### From a checkout

```sh
bash install.sh                                          # Linux, macOS
powershell -ExecutionPolicy Bypass -File .\install.ps1   # Windows
```

### What the installer does

It is a step-by-step wizard with a progress bar. It installs only what is missing and does not
ask you yes/no questions. Your system may still ask for your password once, to install system
packages. It shows each step as it goes:

| Step | Linux | macOS | Windows |
| --- | --- | --- | --- |
| 1. Tools | Rust (rustup), Node 18+, C compiler, git, the audio libraries `libpulse` and `libopus`, and the ALSA/PulseAudio/PipeWire development headers. Uses apt, dnf, pacman or zypper. | Xcode Command Line Tools, Rust (rustup), Node 18+ | Git, rustup, Node.js LTS, Visual Studio C++ Build Tools (all with winget) |
| 2. Source | this checkout, or a clone in the app folder | same | same |
| 3. Daemon | `cargo build --release --locked -p vx-app` | same | same |
| 4. Extension | `npm run build` in `extension/`, copied to the extension folder | same | same |
| 5. Install | `~/.local/bin/vxscribe` (the old one is kept as `vxscribe.prev`) | `~/.local/bin/vxscribe` | `%LOCALAPPDATA%\VXScribe\bin\vxscribe.exe`, added to your PATH |
| 6. Autostart | systemd user service `vxscribe.service`, or a login autostart entry if there is no systemd user session | launchd agent `com.vxscribe.daemon` | Task Scheduler task "VX Scribe" at sign-in, or a Startup folder shortcut if no task can be registered |
| 7. Pairing | registers the Chrome native-messaging helper `com.vxscribe.daemon` for Chrome, Chromium and Brave | same | same, under `HKCU\Software\...\NativeMessagingHosts`, for Chrome, Chromium, Brave and Edge |
| 8. Browser profiles | lists every profile, registers the pairing helper in each picked profile's folder, then the two-click step below for each | same | same (the registry entry covers every folder) |

Node is only needed to build the extension. If yours is older than 18, the installer downloads
Node into its own folder and checks the download's SHA-256.

The daemon does not need the development headers: it loads `libpulse` and `libopus` when it
runs. The installer adds them anyway. `--no-optional-packages` skips them.

**Run it again to update.** The installer rebuilds both parts, swaps the daemon in place and
restarts it. If a recording is running, it waits for the recording to end before restarting
(up to 180 minutes by default). If the new daemon does not start, the previous one is put back.

**Google sign-in.** A release build includes the built-in Google sign-in app only when
`VXSCRIBE_GOOGLE_CLIENT_ID` and `VXSCRIBE_GOOGLE_CLIENT_SECRET` are set (see
[ARCHITECTURE.md](ARCHITECTURE.md), "Built-in Sign-in Apps"). Export both, or point
`VX_BUILD_ENV_FILE` at a private file that has those two lines. The installer reads only those
two lines and never sources the file. Without them, it builds without the built-in Google
sign-in app and says so, and Connect Google then asks for a sign-in app in Settings › Sign-in apps.
The installer will not replace a build that has the built-in Google sign-in app with one that
lacks it unless you pass `--allow-no-google`.

**Google is optional.** Recording, live transcripts and local notes work without any Google
account. Google sign-in is only for Calendar matching and publishing meetings to Drive. No Google
client ID or secret is in this repository, and none is ever committed: the build reads them from
the environment only. To get the built-in Connect Google, bring your own OAuth client:

1. In the [Google Cloud console](https://console.cloud.google.com/apis/credentials), create a
   project, enable the Google Drive API and Google Calendar API, and set up the OAuth consent
   screen (add yourself as a test user while it is in testing).
2. Create an OAuth client ID of type **Desktop app**.
3. Put its two values in a private file outside the repository, for example
   `~/.config/vxscribe-build.env`:

   ```sh
   VXSCRIBE_GOOGLE_CLIENT_ID=<your-client-id>.apps.googleusercontent.com
   VXSCRIBE_GOOGLE_CLIENT_SECRET=<your-client-secret>
   ```

4. Install with `VX_BUILD_ENV_FILE=~/.config/vxscribe-build.env` set (or export the two
   variables). Without them, pass `--allow-no-google`: the build has no built-in sign-in app,
   and you can still add your client later in Settings › Sign-in apps.

Google's documentation says a Desktop-app client secret is not treated as confidential, but it
still does not belong in git: `.env`, `.env.*`, `*.env` and `secrets.json` are ignored.

## Load the extension in your browser profiles (one time each)

Chrome only loads an extension that is not from the Chrome Web Store when you pick it yourself.
That is Chrome's rule, and no script can do it for you: Chrome 137 and newer ignore
`--load-extension`, and an extension loaded through DevTools is gone at the next start.

So the installer's last step lists every browser profile it finds:

- Google Chrome stable, beta, dev and canary; Chromium, including snap and flatpak; Brave, Edge
  and Vivaldi;
- any folder a running browser was started with `--user-data-dir`, and folders such as
  `~/.chrome-*`.

For each profile it shows the browser, the profile's name, whether it is signed in, and whether
VX Scribe is already loaded. Pick profiles by number (`1,3` or `2-5`), `all` or `none`.
`--profiles` (`-Profiles` / `VX_PROFILES` on Windows) picks without asking. With `--yes`, or
without a terminal, it picks all of them.

For each profile you pick, it does this:

- registers the pairing helper in that profile's folder;
- opens a window in that profile, where you go to `chrome://extensions`. Chrome ignores
  `chrome://` addresses given on its command line, so you type it. If the browser is already
  running with a DevTools port that belongs to this profile, `chrome://extensions` opens there
  and Developer mode is turned on for you;
- copies the folder path to your clipboard;
- after you press Enter, reads the profile's settings (read-only) until VX Scribe shows up there.
  If it doesn't, you can try again or type `s` to skip that profile.

Without a terminal it opens nothing. Profiles still to do are listed in the installer's
closing notes. In each profile:

**1. Turn on Developer mode** with the switch at the top right.

![Developer mode switch, top right of chrome://extensions](installer/assets/01-developer-mode.png)

**2. Click Load unpacked** and choose the extension folder.

![Load unpacked button, top left of chrome://extensions](installer/assets/02-load-unpacked.png)

| OS | Folder to choose | Paste the path in the folder picker |
| --- | --- | --- |
| Linux | `~/.local/share/vxscribe-app/extension` | Ctrl+L, Ctrl+V, Enter |
| macOS | `~/Library/Application Support/VX Scribe/extension` | Cmd+Shift+G, Cmd+V, Return |
| Windows | `%LOCALAPPDATA%\VXScribe\extension` | click the address bar, Ctrl+V, Enter |

The folder stays the same across updates. After an update, click the extension's reload button
on `chrome://extensions`.

**Snap and flatpak browsers** cannot read `~/.local`. For them the installer copies the extension
to a folder in the browser's own sandbox, and refreshes that copy on every run:
`~/snap/chromium/common/vxscribe-extension`, or `~/.var/app/<app id>/vxscribe-extension` for
flatpak. Load that folder instead. Pairing may not work in these browsers, because the sandbox may
not let them start the `vxscribe` pairing helper. If the extension cannot pair, paste the owner
token from `~/.config/universal-vxscribe/owner_token` into its Options page.

Leave Developer mode on. With it off, Chrome's **Safety Check** lists VX Scribe as an extension
that "may be unsafe" because "Chrome can't verify where this extension comes from". Chrome says
that of every extension that is not from the Chrome Web Store. Keep it: do not click Remove.

In a terminal that can show pictures (kitty, Ghostty, iTerm2, WezTerm, Konsole, foot), the
wizard shows the two screenshots inline. In any other terminal, including inside tmux, it opens
them in your image viewer.

## Your Deepgram key

The installer does not ask for a Deepgram API key. When you first click the VX Scribe icon in
Chrome, the extension's first-run screen asks for it. The key is kept by the daemon, never by
the extension. If `DEEPGRAM_API_KEY` is already set in your environment or shell profile, the
daemon finds it there, and the installer's last screen tells you so.

## Uninstall

The uninstaller keeps your recordings, meetings and settings unless you ask it to delete them.

```sh
# Linux, macOS
curl -fsSL https://raw.githubusercontent.com/jdgafx/vxscribe/main/uninstall.sh | bash                  # keeps recordings
curl -fsSL https://raw.githubusercontent.com/jdgafx/vxscribe/main/uninstall.sh | bash -s -- --purge    # deletes them too
bash uninstall.sh [--purge]                                         # from a checkout
```

```powershell
# Windows
irm https://raw.githubusercontent.com/jdgafx/vxscribe/main/uninstall.ps1 | iex                      # keeps recordings
$env:VX_PURGE=1; irm https://raw.githubusercontent.com/jdgafx/vxscribe/main/uninstall.ps1 | iex     # deletes them too
.\uninstall.ps1 [-Purge]                                            # from a checkout
```

It removes:

- the autostart (systemd service, launchd agent, or scheduled task and Startup shortcut);
- the daemon and its `.prev` backup;
- the Chrome pairing helper, including the copies in each profile folder it was registered in;
- the app folder: extension, build source and install logs;
- the extension copies for snap and flatpak browsers.

It will not stop a recording that is in progress unless you pass `--force` / `-Force`. It does not
remove Rust, Node or system packages. Last, remove VX Scribe from `chrome://extensions` yourself,
because Chrome does not let a script do that.

## Where your data lives

| What | Linux and macOS | Windows |
| --- | --- | --- |
| Recordings (FLAC/Opus) | `~/.local/share/universal-vxscribe/recordings` | `%USERPROFILE%\.local\share\universal-vxscribe\recordings` |
| Meetings: transcripts and notes | `~/.local/share/universal-vxscribe/meetings` | `%USERPROFILE%\.local\share\universal-vxscribe\meetings` |
| Live extension sessions | `~/.local/share/universal-vxscribe/live` | `%USERPROFILE%\.local\share\universal-vxscribe\live` |
| Database | `~/.local/share/universal-vxscribe/vxscribe.db` | `%USERPROFILE%\.local\share\universal-vxscribe\vxscribe.db` |
| Settings, sign-ins, API keys (`secrets.json`, 0600) | `~/.config/universal-vxscribe` | `%USERPROFILE%\.config\universal-vxscribe` |
| Installed extension, build source, install logs | Linux `~/.local/share/vxscribe-app`, macOS `~/Library/Application Support/VX Scribe` | `%LOCALAPPDATA%\VXScribe` |

`XDG_DATA_HOME` and `XDG_CONFIG_HOME` move the first five on Linux and macOS. Daemon logs:
`journalctl --user -u vxscribe` on Linux and `~/Library/Logs/vxscribe.log` on macOS.

## Installer options

| `install.sh` | `install.ps1` | What it does |
| --- | --- | --- |
| `--yes` | `-Yes` / `VX_YES=1` | no pauses (automatic when there is no terminal) |
| `--dry-run` | `-DryRun` / `VX_DRY_RUN=1` | print every step, change nothing |
| `--os linux\|macos` | | with `--dry-run`: walk through the other system's steps |
| `--no-browser` | `-NoBrowser` / `VX_NO_BROWSER=1` | don't open Chrome, the file manager or the pictures |
| `--profiles all\|none\|<list>` | `-Profiles` / `VX_PROFILES` | browser profiles to load VX Scribe in, by their number in the printed list (`1,3`, `2-5`); default: ask, or all with `--yes` or no terminal |
| `--restart-now` | `-RestartNow` / `VX_RESTART_NOW=1` | don't wait for a running recording to end. The daemon finishes an interrupted recording when it starts again. |
| `--allow-no-google` | `-AllowNoGoogle` / `VX_ALLOW_NO_GOOGLE=1` | allow a build without the built-in Google sign-in app |
| `--no-optional-packages` | | skip the audio development headers |

Environment variables for both installers:

| Variable | Purpose |
| --- | --- |
| `VX_REPO_URL` | git URL to build from |
| `VX_REF` | branch or tag to build |
| `VX_BUILD_ENV_FILE` | file with the two Google build lines |
| `VX_CHROME_BIN` | browser program for profiles in custom `--user-data-dir` folders (default: the first Google Chrome found) |
| `VX_CHROME_USER_DATA_DIR` | a `--user-data-dir` folder to list even when the scan does not find it |
| `VX_CHROME_CDP_PORT` | DevTools port of the browser running `VX_CHROME_USER_DATA_DIR`, for when its process cannot be read. A running browser's port is otherwise read from its command line. |
| `VX_IMAGE_PROTOCOL` | `kitty`, `iterm`, `sixel`, `viewer` or `none` |
| `VX_RECORDING_WAIT_MIN` | how long to wait for a running recording to end before giving up (default 180) |
| `VX_INSTALL_NO_OPEN=1` | never open a window: no image viewer, file manager or browser window (automatic when there is no terminal; use it for tests) |

## Platform status

- **Linux:** the installer and uninstaller have run end to end on Ubuntu with systemd and KDE:
  - install over an existing install;
  - uninstall (recordings checked byte for byte afterwards);
  - reinstall.
- **macOS:** `install.sh` and `uninstall.sh` pass shellcheck and a `--dry-run --os macos`
  walkthrough, but have not run on a Mac. The daemon's own desktop recording uses
  PulseAudio/PipeWire, which macOS does not have, so on a Mac you record through the Chrome
  extension.
- **Windows:** `install.ps1` and `uninstall.ps1` pass PSScriptAnalyzer and a `-DryRun`
  walkthrough, but have not run on Windows. The daemon itself does not compile for Windows yet:
  `crates/vx-app` imports `std::os::unix` unconditionally (`main.rs`, `auth.rs`,
  `extension_host.rs`, `meetings.rs`). Until that is ported, the installer stops at the build step
  and shows the compiler error.

## Regenerating the screenshots

The screenshots come from a real `chrome://extensions` page. They show only the toolbar strip,
never the list of installed extensions. With a Chrome that has Developer mode on and a
DevTools port open (Playwright must be resolvable by Node):

```sh
node installer/tools/capture-screenshots.cjs <devtools-port> /tmp/vx-shots
node installer/tools/annotate-screenshots.cjs /tmp/vx-shots installer/assets   # ImageMagick draws the arrows
```

## Installer tests

```sh
bash installer/test/profiles.test.sh
```

This runs the profile scan and the profile step against real Chrome folders. Each folder is made
by starting Chrome headless with `--user-data-dir`, under a temporary HOME. The test opens no
window. It needs Google Chrome or Chromium (`VX_TEST_CHROME`), Node 22+ and cargo.

For how the daemon and the extension work, see [ARCHITECTURE.md](ARCHITECTURE.md).

## How updates reach this repository

Development happens on a private branch with its own history. Public `main` has unrelated
history: each release copies that branch's tree onto `main` as one commit, after a secret scan.
`scripts/publish-public.sh` does this. It runs gitleaks and a check for personal identifiers on
the exact tree first and stops if either finds anything.

## License

MIT, as declared in `Cargo.toml`. See [LICENSE](LICENSE).

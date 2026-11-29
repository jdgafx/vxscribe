# Universal VXScribe — Architecture & Parallel Worker Contract

## Core Architectural Mandates
1. **100% Truly Bundled / Zero External Runtime Dependencies**
   - Single Rust binary (`vxscribe`) with embedded SQLite (`rusqlite` bundled), pure-Rust TLS (`reqwest` + `rustls-tls`), pure-D-Bus KDE StatusNotifierItem tray (`ksni` over `zbus`), and compile-time embedded web UI (`rust-embed`).
   - **Zero runtime calls** to `rclone`, `gws`, `ffmpeg`, `parec`, `pactl`, `claude` CLI, or Docker.
   - **Native In-Process Audio & Encoding (Zero `-dev` Packages Needed):**
     - Passive read-only PipeWire/PulseAudio capture via runtime `dlopen` (`libloading`) of `libpulse-simple.so.0` and `libpulse.so.0` (`PA_STREAM_RECORD` only). Never creates virtual sinks, never loads modules, never modifies card profiles or defaults — so it coexists with any audio-routing guard the desktop runs.
     - In-process pure-Rust FLAC (`flacenc`) and WAV (`hound`) encoders, plus Ogg/Opus (`ogg` container + optional runtime `dlopen` of `libopus.so.0`).
2. **100% Platform-Independent & Botless**
   - Never joins or requests admission to any call. Works across Chrome (Meet/Zoom/Teams/Webex), Zoom, Teams, Discord, Slack, speakerphone/Bluetooth HFP/A2DP, and Android phone companion.
3. **Deepgram Credits Default + Pluggable STT/TTS/LLM + Live "Refresh to Newest"**
   - Default STT: Deepgram `nova-3`.
   - **`Ctrl+G` Deepgram Key Auto-Discovery:** Other local tools commonly read `DEEPGRAM_API_KEY` from the environment (exported in `~/.profile` or `~/.bashrc`). `vx_core::config::SecretStore::resolve_provider_key` and `vx_core::discover_deepgram_api_key` check:
     1. Chmod-600 VXscribe secret store (`$XDG_CONFIG_HOME/universal-vxscribe/secrets.json`)
     2. Process environment variable `DEEPGRAM_API_KEY`
     3. Safe read-only parser (no shell execution, never prints values) of `~/.profile`, `~/.bashrc`, and `~/.config/environment.d/*.conf` so `systemd --user` services also discover the key automatically.
   - Live model catalog refresh (`ModelCatalogRefresher`) queries live `/models` endpoints (Deepgram, OpenRouter, OpenAI, Groq, Gemini), auto-selects newest recommended STT/TTS/LLM models, and caches them in SQLite.
4. **Exact Same App on Android (Private Sideloaded APK + Instant PWA)**
   - Shared `ui/` embedded into `vxscribe` AND packaged into `android/` APK built reproducibly via `android/Dockerfile`, served at `/download/vxscribe.apk`.
   - Phone pairs ONCE via QR code (`vxscribe://pair?data=...`) over private Tailscale/LAN with a permanent 256-bit bearer token (stored SHA-256 hashed in SQLite). Android holds ZERO cloud OAuth tokens and never re-signs in.

---

## Workspace Layout & Zero-Overlap Worker Boundaries

`crates/vx-core` is the **stable shared interface contract** established in Stage 0. Stage 1 workers **must not edit `crates/vx-core` or root `Cargo.toml`** unless coordinated sequentially, guaranteeing zero merge conflicts across all 4 parallel worktrees.

| Worker | Owned Paths (Exclusive) | Responsibilities |
| --- | --- | --- |
| **Stage 0 (Contract)** | `Cargo.toml`, `ARCHITECTURE.md`, `crates/vx-core/**` | Domain types, fail-closed `VxError`, XDG config + chmod-600 `SecretStore`, `Ctrl+G` Deepgram key discovery, bundled SQLite schema + crash-safe job queue, and all async trait contracts. |
| **Worker 1 (`vx-audio`)** | `crates/vx-audio/**` | Runtime `dlopen` `libpulse.so.0` + `libpulse-simple.so.0` passive capture (`L=Mic`, `R=Speaker Monitor`), speakerphone mono auto-detect, mid-call device-switch resilience, live RMS/peak telemetry, pure-Rust FLAC/WAV + Ogg/Opus (`ogg` + `libopus.so.0`) encoding, and botless meeting detector that only reads the audio server's stream list: one app that both captures a microphone and plays audio is a call (any browser tab or native client); named apps (Zoom, Teams) and, where a DevTools port is open, a meeting tab title add confidence. |
| **Worker 2 (`vx-providers`)** | `crates/vx-providers/**` | Deepgram Nova-3 default + OpenAI + Groq + AssemblyAI + Gemini + OpenRouter + optional local whisper.cpp STT; Deepgram Aura + OpenAI + ElevenLabs + Gemini + OpenRouter TTS; OpenRouter default + OpenAI + Anthropic + Gemini + optional local CLI hook LLM; live `"Refresh to Newest"` `ModelCatalogRefresher` for all live `/models` APIs; smart creative folder namer, speaker mapping, and structured Markdown notes generator. |
| **Worker 3 (`vx-cloud`)** | `crates/vx-cloud/**` | Built-in OAuth 2.0 + PKCE localhost callback (any number of Google Workspace/Personal and Microsoft 365 accounts); native Google Drive REST API v3 publisher (`01_Summary_and_Notes.md`, `02_Transcript.md`, `03_Transcript.json`, `04_Recording.*`, `INDEX.md`; scope `drive.file`, so only folders and files VXScribe creates); unified Google Calendar + Gmail invites, Microsoft Graph Calendar + Mail, Apple iCloud CalDAV, and generic ICS feed sync; per-meeting account router (Work vs Personal + 1-click override). |
| **Worker 4 (`vx-app`, `ui`, `android`)** | `crates/vx-app/**`, `ui/**`, `android/**` | Full `vxscribe` daemon & CLI (`serve`, `doctor`, `install-systemd`), `axum` HTTP + WebSocket server (record/stop, live L/R meters, calendar events, provider settings + `"Refresh to Newest"`, OAuth connect flows, meeting library with Drive links, Android upload endpoint, QR pairing + Bearer auth middleware, `/download/vxscribe.apk`), background SQLite job runner, `ksni` KDE tray controls, responsive desktop + mobile PWA (`ui/`), and Android APK wrapper (`android/` with Foreground Service recorder + `Recordings/Call` & `Voice Recorder` auto-watcher + reproducible Docker build). |

---

## Core Trait Contracts (`crates/vx-core/src/traits.rs`)

- **`AudioCapturer`** (`vx-audio`)
  - `start(&self, config: CaptureConfig) -> VxResult<()>`
  - `stop(&self, session_id: Uuid) -> VxResult<CaptureArtifact>`
  - `active_session(&self) -> Option<Uuid>`
  - `subscribe_levels(&self) -> broadcast::Receiver<AudioLevels>`
- **`MeetingDetector`** (`vx-audio`)
  - `poll_once(&self) -> VxResult<Option<DetectedMeeting>>`
- **`SttProvider`** (`vx-providers`)
  - `vendor(&self) -> ProviderVendor`
  - `default_model(&self) -> &str`
  - `transcribe(&self, request: SttRequest) -> VxResult<Transcript>`
- **`LlmProvider`** (`vx-providers`)
  - `vendor(&self) -> ProviderVendor`
  - `default_model(&self) -> &str`
  - `complete(&self, request: LlmRequest) -> VxResult<LlmResponse>`
  - `generate_meeting_notes(&self, transcript: &Transcript, calendar_event: Option<&CalendarEvent>, model_override: Option<&str>) -> VxResult<MeetingNotes>`
- **`ModelCatalogRefresher`** (`vx-providers`)
  - `vendor(&self) -> ProviderVendor`
  - `fetch_live_models(&self) -> VxResult<Vec<ModelCatalogEntry>>`
- **`CalendarProvider`** (`vx-cloud`)
  - `list_events(&self, account: &ConnectedAccount, window_start: DateTime<Utc>, window_end: DateTime<Utc>) -> VxResult<Vec<CalendarEvent>>`
- **`DrivePublisher`** (`vx-cloud`)
  - `publish_meeting(&self, account: &ConnectedAccount, bundle: &PublishBundle) -> VxResult<PublishedMeetingLinks>`

---

## Fail-Closed Policy
All unimplemented scaffold methods return `Err(VxError::NotImplemented { subsystem, feature })`. No mock implementations, no synthetic fallback data, and no optimistic success returns on failure.

---

## Built-in Sign-in Apps
Connect Google / Connect Microsoft work with no setup because the sign-in apps are built into the binary (`crates/vx-app/src/accounts.rs`, `BuiltinClients`). Settings › Sign-in apps (saved in `secrets.json`) or the process environment (`GOOGLE_CLIENT_ID`, `GOOGLE_CLIENT_SECRET`, `MS_CLIENT_ID`) override them.
- **Google:** the Desktop-app client ID and secret come from the build environment, never from git. Build releases with:
  `VXSCRIBE_GOOGLE_CLIENT_ID=... VXSCRIBE_GOOGLE_CLIENT_SECRET=... cargo build --release -p vx-app`
  **A release build (`--release`) without both values stops with an error** naming the missing variable (`crates/vx-app/build_check.rs`, run by `build.rs`). Debug builds and tests compile with a `cargo:warning`; to build a release without Google sign-in on purpose, set `VXSCRIBE_ALLOW_NO_GOOGLE=1`. In a build without them, the home screen, the setup wizard and Connect Google all say that this copy was built without a Google sign-in app and that one can be added in Settings › Sign-in apps.
  Where the values come from: the Google Cloud project's OAuth client of type "Desktop app" (APIs & Services › Credentials). Whoever builds the release keeps them outside the repository, for example in a `0600` file they `source` before `cargo build --release -p vx-app`, or in their CI system's secret store as two masked variables of these names. Nothing in git holds them, and the build prints neither value.
  Google treats a Desktop-app client as public: the built-in secret is readable from the binary and is not relied on to keep anything confidential (PKCE and the loopback `state` protect the sign-in).
- **Where sign-ins are kept:** OAuth tokens and saved sign-in apps are plain JSON in `secrets.json` (file `0600`, folder `0700`), readable by any process of the same OS user, as with other local tools that cache tokens; no OS keyring is used. Remove (Recorder › Accounts) deletes the token and the account on this computer only; the grant stays at Google (myaccount.google.com/connections) or Microsoft (that account's app permissions) until withdrawn there.
- **Microsoft:** a public client (no secret), so its Application (client) ID is the constant `MICROSOFT_CLIENT_ID` in `accounts.rs`. Registration: any organizational directory + personal accounts, platform "Mobile and desktop applications", redirect URIs `http://127.0.0.1/callback` (what the app sends; added through the manifest) and `http://localhost/callback` (older builds), public client flows on, delegated `openid email offline_access User.Read Calendars.Read`).

---

## Chrome Extension: Live Transcription (`extension/`)
Botless live transcript for dictation and any browser meeting. The extension records; the daemon holds the Deepgram key, keeps the audio on disk and streams it to Deepgram.

- **Capture (MV3 offscreen document, `extension/offscreen.js`):** the microphone (`echoCancellation`, `noiseSuppression`, `autoGainControl`) is channel 0 ("Me"), and the meeting tab (`chrome.tabCapture`) is channel 1 (remote speakers, played back to you). Both run at 16 kHz in one 2-channel stream. Dictation is the microphone alone, one channel, with speakers told apart by diarization.
- **Noise and speech:** the browser's own processing runs first, then the speech gate (`extension/lib/vad.js`). It compares energy against an adaptive noise floor and checks spectral flatness and the share of energy in the 80-4000 Hz voice band. It needs two 20 ms subframes in a row to open, keeps 200 ms of pre-roll and a 400 ms hangover, and lowers non-speech by 20 dB. It never drops or zeroes samples, so a misjudged word is still in the recording, and timestamps and channel alignment are unchanged; a gate turned off in Options keeps the same 200 ms delay. Deepgram adds `vad_events`, `endpointing=300` and `utterance_end_ms=1000`.
- **Never lose audio:**
  - The extension sends numbered 100 ms frames of 16-bit PCM over `/ws/live` (frame = u32 LE seq + PCM).
  - Every frame goes to IndexedDB first and is deleted only after the daemon's `ack` (`extension/lib/uplink.js`).
  - The daemon appends frames to `<data>/live/<id>/audio.pcm` and fsyncs before acking (`crates/vx-app/src/live.rs`).
  - Reconnects use backoff with jitter. `ready.next_seq` says how many frames the daemon already holds, and the extension replays the rest.
  - A daemon restart reopens open sessions from disk (`live::recover`).
  - A full disk is not fatal. A frame whose write fails is cut back off `audio.pcm` (a torn frame would shift every later frame), the daemon sends a non-fatal `error` and closes, and the extension reconnects with backoff and resends from the last durable frame. `ready.next_seq` counts only fsynced frames.
  - If Deepgram stays unreachable for 30 s after Stop (with all audio in), the meeting is saved anyway and queued for batch transcription.
  - Closing the meeting tab stops and saves the meeting (`chrome.tabs.onRemoved` in `sw.js`), which also releases the microphone. A tab that only navigates keeps recording.
  - An open meeting session (not dictation) that receives no audio from any client for 5 minutes is saved with what is on disk (`live::finish_if_abandoned`; `VXSCRIBE_LIVE_ABANDON_SECS` overrides this in tests). It ends when its audio did. This covers a browser that crashed or was closed and never reopened, and an extension reload. A browser that reopens first uploads what it buffered (`recoverInterrupted`). A full disk does not count, because the extension keeps sending. A daemon restart starts the clock again.
  - Any job whose provider gives no HTTP answer at all (`vx_providers::NETWORK_REQUEST_FAILED`: offline, DNS, reset) is requeued without using up attempts and retried every minute until the network is back, so an outage never fails a meeting (desktop recordings included). A provider that answers with an error still fails after its attempts.
  - Fault-tested end to end with `test/e2e/fault/` (see there): daemon SIGKILL mid-stream, Deepgram connection cut, half-open stall, full disk, offline at Stop, and SIGKILL of a desktop recording.
- **Deepgram (`crates/vx-providers/src/live.rs`):**
  - Streaming parameters: `wss://api.deepgram.com/v1/listen?model=nova-3&encoding=linear16&sample_rate=16000&channels=N&multichannel=…&diarize=true&smart_format=true&punctuate=true&interim_results=true&vad_events=true&endpointing=300&utterance_end_ms=1000`.
  - The worker streams from the disk file. After a drop it reconnects and replays from the earliest point no channel has finalized, and `Stitcher` offsets the new connection's timestamps and drops words already final.
  - Finals are appended to `finals.jsonl`. `CloseStream` flushes at Stop, and `KeepAlive` is sent while idle.
- **Output:**
  - One formatter (`vx_providers::transcript_doc`) is used for `02_Transcript.md` (local folder and Drive), `GET /api/meetings/{id}/transcript?format=md|txt` (any meeting) and `GET /api/live/sessions/{id}/transcript?format=md|txt` (the extension's download).
    - Header: title, date, duration, participants, invitees when a calendar event matched, and source.
    - Body: paragraphs `[mm:ss] Name: text`, one per speaker turn, split at about 120 words.
    - Prerecorded utterances are split wherever their words change speaker: Deepgram ends an utterance at a pause, so a reply within a fraction of a second shares an utterance with the question.
    - Names: the microphone channel is Settings › Your name (`host_name`), else "Me". Voices on the meeting tab are "Remote 1", "Remote 2" unless the notes step matched an invitee with high confidence. Single-channel recordings use "Speaker n". The raw speaker ids in the transcript JSON are never changed.
  - A finished meeting session becomes an ordinary meeting: a FLAC in `recordings/`, its live transcript (after mic-bleed dedupe) shown at once, and a Transcribe job that runs Deepgram's prerecorded nova-3 on the FLAC (`multichannel`, `diarize`, `smart_format`, `punctuate`, `paragraphs`, `utterances`).
    - The prerecorded transcript replaces the live one, because it has one diarization over the whole meeting: live speaker numbers restart on every reconnect, the prerecorded ones never change mid-meeting.
    - If the prerecorded pass fails, or hears nothing, the meeting goes on to notes with the live transcript (`refine_existing`). If the network is down, the pass is retried until it is back.
    - Each extension meeting is therefore transcribed twice (live and prerecorded).
  - Dictation sessions keep the live transcript and go straight to Summarize.
  - If live transcription could not finish (no key, key refused), the meeting is queued for batch transcription instead.
- **Auth and pairing:**
  - The manifest `key` pins the extension ID to `ceoaaengebmlofhfbgihcbcpbpjoemak` (`auth::EXTENSION_ID`). Only that `chrome-extension://` origin passes `is_local_owner`, and it still needs the owner token (subprotocol `vx-bearer.<token>`).
  - The token comes from the native-messaging host `com.vxscribe.daemon` (`vxscribe extension-host`, registered by `vxscribe install-extension-host` for Chrome, Chromium and Brave). The host answers only that origin.
  - The extension stores the daemon URL and owner token in `chrome.storage.local`. The Deepgram key never leaves the daemon.
- **UI (popup, first run, light, export):**
  - **First run** (`welcome.html`, opened by `chrome.runtime.onInstalled` on a fresh install only, and from the popup's "Setup & mic test"): pairs with the daemon; reads the Deepgram key state from `GET /api/settings` (configured + where: saved, environment, shell profile) and shows "Key found, Test it", or a field to paste one; checks either with `POST /api/providers/verify {vendor:"deepgram", api_key?}`, which asks Deepgram `GET /v1/projects` (free) from the daemon and saves a typed key to `secrets.json` only if Deepgram accepts it. The key never stays in the extension. A mic test shows a level meter for 4 s, records 3 s, plays it back and releases the mic (`lib/media.js`). Tab capture has no runtime prompt; the page says Chrome grants it per click on the toolbar button.
  - **Recording light** (`lib/light.js`, `syncLight` in `sw.js`): a red `REC` badge, a red toolbar icon (`icons/rec*.png`) and a "RECORDING" tooltip while the recorder holds the mic, plus a red "Recording · m:ss" bar in the popup. It turns on when the recorder's start reply says the mic is open, and off when its stop reply says every track is stopped. The same moment Chrome drops the tab from `chrome.tabCapture.getCapturedTabs()`, so Chrome's own captured-tab mark matches. If the recorder page goes away, the light goes off too. While interrupted it shows an amber `!` (not recording).
  - **Export** (`lib/export.js`): one click on Markdown or Text, in the popup or on any row of the recordings list (side panel), fetches the daemon's formatted transcript once, copies it to the clipboard and saves the same bytes as a file (the daemon's file name). There is no reformatting, so any change to the daemon's format passes straight through.
- **Build and test:**
  - `cd extension && npm test` runs the unit tests (VAD, PCM framing, uplink reconnect/replay, live view).
  - `npm run build` writes `extension/dist/`, which you load unpacked.
  - `E2E_DEEPGRAM=1 npm run e2e` runs headless Chromium dictation with a fake two-voice mic and a SIGKILL plus restart of the daemon mid-stream.
  - `E2E_DEEPGRAM=1 node test/e2e/meeting-stream.mjs` runs meeting mode over the same protocol with a stereo WAV.
  - With `E2E_NO_KEY=1` instead, both run with a daemon that finds no Deepgram key: no external call, and the audio is kept and queued for batch transcription.
  - Both start this checkout's daemon on its own port and in its own XDG folders.
  - `npm run e2e:ui` (`test/e2e/ui-flow.mjs`) is the UI end to end, in a test Chromium on a private PipeWire whose only "microphone" is a TTS voice (`PULSE_SOURCE`); the user's audio server is never changed. It covers first run (key found and tested, a bad key refused and not saved, the mic test and its release), a real meeting recording (tab capture allowed for the test browser with `--allowlisted-extension-id`, the other voice played in the tab), the light on, the light off at Stop with no source-output left and the tab no longer captured, and export from the popup and the recordings list (file and clipboard equal the daemon's transcript, both speakers present). It saves screenshots to `docs/extension-ui/`. Playwright's default `--mute-audio` is dropped (a muted tab is captured as silence), and `--use-fake-ui-for-media-stream` is not used (it answers tab capture with "Requested device not found").
  - `npm run e2e:meeting` (`test/e2e/private-audio.sh node test/e2e/meeting-browser.mjs`) runs real browser meetings.
    - Setup: headless Chromium with tab capture (`--allowlisted-extension-id`, so no toolbar click is needed) and a three-voice TTS meeting. The mic and the speakers are a private PipeWire server, so nothing reaches the real audio devices.
    - Scenarios (each is a separate meeting):
      - normal Stop
      - meeting tab closed
      - browser SIGKILLed and never reopened
      - browser SIGKILLed and reopened
      - extension reloaded
      - daemon SIGKILLed and restarted
    - Each scenario checks the FLAC channels, that the prerecorded pass ran, the header, and that every line appears once. It also checks the speaker labels: mic lines are the host's name, no tab line is the host, each remote voice keeps one label through the meeting, including across reconnects, and the two remote voices get different labels.
    - The fixture needs the piper voices en_US-ryan-high and en_US-amy-medium. Deepgram's diarizer merges two similar synthetic voices, such as two espeak voices or two male piper voices. With `E2E_LOOSE_DIARIZATION=1` that last check is only reported.
  - `node test/e2e/gate-speech.mjs AUDIO_DIR` measures the speech gate on that TTS speech. Speech must stay within 1 dB, including quiet speakers, and the noise between lines must be lowered by about 20 dB, not zeroed. The daemon adds no gate of its own: the recording and the prerecorded pass use the audio as captured.
  - `npm run e2e:mic` checks microphone lifetime on the real machine: an idle daemon or extension holds no `pactl list source-outputs` stream; on Record each opens one; on Stop, a failed start, or the recorder page closing, none is left; other apps' streams keep their ids. Streams are matched by owning process id, never by name.
- **Microphone lifetime:** the mic opens only on Record. Stop ends every track (mic and tab), closes both AudioContexts and the worklet, and the offscreen document closes once the session is saved; a failed start, a Stop while the mic is still opening, a mic re-acquired after Stop, and the document unloading (`pagehide`) all release it too (`extension/lib/media.js`). The daemon's meeting auto-detection (`auto_detect_meetings`) is off by default and never counts a desktop voice assistant (Claude, ChatGPT) as a meeting.

---

## Think out loud
One person talking freely for minutes or hours, filed as a type of its own ("Think out loud") with the full transcript and an organized write-up instead of meeting notes.

- **Start/stop (one click each):** the extension popup ("Think out loud (mic only)", live mode `think`: one mic channel, streamed and spooled like dictation), the tray ("Think Out Loud (mic only)") and the web UI (`POST /api/record/start {"kind":"think"}`: the native capturer with `CaptureConfig.mic_only`, so the speaker monitor is dropped at encode and crash recovery keeps it mono), and the phone web app (below).
- **Never lose audio:** the same spool as meetings (frames fsynced to `<data>/live/<id>/audio.pcm`, IndexedDB on the extension side), and the same autosave when the browser or extension dies (`finish_if_abandoned` covers think sessions, not only meetings).
- **Sources:** `chrome-extension:think`, `desktop:think`, `think:<platform>:<device>` (phone upload with `X-VX-Kind: think`); `vx_providers::transcript_doc::is_think_out_loud` recognises all of them. No calendar match; every voice in the transcript is the host (Settings › Your name).
- **Pipeline:** the prerecorded nova-3 pass (`smart_format`, `paragraphs`, `utterances`) replaces the live transcript, then `vx_providers::think` writes the write-up with the notes LLM the daemon already uses (`default_llm_vendor` / `default_llm_model`): title, summary, key ideas by topic, decisions, to-dos (checkboxes), open questions, coding tasks with the project as named, and a few verbatim quotes. A long session is written up in parts, then merged. Files: the usual `01_Summary_and_Notes.md` (the write-up), `02..04`, local folder and Drive.
- **Prompt:** `crates/vx-providers/prompts/think-out-loud.md` (built in). A copy at `~/.config/universal-vxscribe/prompts/think-out-loud.md` overrides it without a rebuild.
- **No notes model** (no key, CLI not installed): the transcript is filed alone, and `01_Summary_and_Notes.md` says why under "## No write-up". Retry (desktop or phone) writes it up later in the same folder.
- **E2E:** `test/e2e/private-audio.sh node test/e2e/think-browser.mjs` (popup button, 2-minute TTS monologue, Stop; browser SIGKILLed mid-session; tab capture on a plain page) and `test/e2e/private-audio.sh node test/e2e/desktop-think-ui.mjs` (web UI button, native recorder: one channel, speaker audio left out).

## Phone web app (the same app on the phone)
The daemon's web UI (`ui/`) is an installable PWA: same library, meeting pages, write-ups, transcript/summary export, Retry and Delete on the phone and the desktop. Settings, cloud sign-ins and pairing stay on the desktop, where the keys and tokens live.

- **Reaching the desktop:** HTTPS on the tailnet with `tailscale serve` (browsers allow the microphone, the service worker and Install only over HTTPS). The proxied requests carry `X-Forwarded-For`, so the phone is never the local owner; it uses its paired device token. Pairing: with `external_base_url` set to the https address, Recorder › Generate Pairing QR encodes `https://<host>/#token=<token>`; the camera opens it in Chrome and the app keeps the token.
- **Recording on the phone** (`ui/recorder.js`, `ui/phone-store.js`): Record and Think out loud use the phone's microphone (MediaRecorder, Opus in WebM, 1 s chunks written to IndexedDB as recorded, screen wake lock). Offline or with the desktop unreachable, recordings wait on the phone and upload by themselves (`POST /api/upload`, `Idempotency-Key: pwa:<id>`, recorded times); a closed or crashed app keeps what was recorded and queues it at the next start.
- **Share target:** voice memos and call recordings shared from any app (`/share-target`, handled by the service worker) queue and upload the same way.
- **Offline:** the app shell is cached; the library and the meetings last opened are kept on the phone and shown with an "Offline" note.
- **Needs the desktop:** transcription, write-ups and Drive publishing run in the daemon (the notes model is the desktop's), so they happen once the phone can reach it.
- **Limits on a phone browser:** it records the microphone only (Android browsers cannot capture other apps' or call audio; share their recordings instead). Recording with the screen off depends on Android keeping Chrome running; the screen is kept on while recording. The `android/` APK (foreground service) is the fallback for screen-off recording.
- **E2E:** `test/e2e/private-audio.sh node test/e2e/phone-pwa.mjs` (Galaxy emulation, touch, mobile UA, a TLS proxy that forwards like `tailscale serve`: pair, installability, Think out loud with the network dropped mid-session, app killed mid-recording, share target, a 10-minute offline recording).

## Live transcript everywhere (dashboard and phone)
Every recording shows its words live in the web UI on the desktop and on the phone, whoever records it: the extension (meeting, dictation, Think out loud), the daemon's own recorder (Record, Think out loud, the tray, auto-detection) and the phone app's microphone.

- **Feed (`/ws/live/watch`, owner or paired device, read-only, subprotocol `vx-live-watch`):** first a `snapshot` of the sessions running now, each with its finals so far, the current interim words per channel and `final_seq`. After it, every session's events (`session`, `transcript`, `status`, `finalized`), tagged with `session_id`. It is subscribed before the snapshot is taken.
  - Finals are numbered (`seq`), and a viewer drops any final at or below the number it has.
  - A reconnecting viewer gets a fresh snapshot that replaces what it shows, so no line appears twice and none is missing.
  - A viewer that falls behind gets a new snapshot instead of a gap. A page opened mid-recording catches up, then streams.
- **Live-words sessions (`LiveMeta.mirror`):** the words of a recording that another path saves. They go through the same Deepgram streaming, stitcher and labels as the extension. They never become a meeting, keep no audio after they end (the folder is deleted), are left out of `GET /api/live/sessions` (the extension's recordings list), and are closed at daemon start. An abandoned one is closed like an abandoned meeting.
  - **Desktop recorder:** `live::mirror_native_capture` follows the capturer's staged PCM (`recordings/.<id>.pcm.partial`, 16 kHz stereo, left = mic). Record uses both channels; Think out loud uses the mic only. The recording, its FLAC and its batch transcription are unchanged.
  - **Phone app** (`ui/live-tap.js`, `ui/live-worklet.js`): while it records, the microphone is also sent in real time as 16 kHz PCM frames over `/ws/live`, with `mirror: true` and the extension's frame protocol.
    - Reconnects use backoff, and unacknowledged frames (up to 5 minutes) are resent. A longer outage continues as a new live-words session.
    - The recording itself is still MediaRecorder kept on the phone and uploaded after Stop (or later, offline), exactly as before. A failure of the live stream only turns live words off.
  - A paired device may open only live-words sessions, and only its own (`origin = device:<id>`). The extension's sessions belong to the owner.
- **Labels:** the label a voice gets live is the one the saved transcript gives it. The microphone channel is Settings › Your name (`host_name`, else "Me"). Meeting-tab voices are "Remote n", one-channel recordings "Speaker n", and Think out loud is always the host. `GET /api/meetings/{id}` adds `speaker_labels` (raw id to name, same as the transcript export), so the meeting page on desktop and phone never shows "Channel 0".
- **UI (`ui/live.js`):** a "Live transcript" card, on the dashboard and the phone home screen, with one block per running session (title, where it is recorded, Live or Ended). Final words are shown normally and interim words in grey italics, replaced as they firm up. After Stop the block keeps the final text, with a link to the meeting where there is one.
- **E2E:** `test/e2e/private-audio.sh node test/e2e/live-ui.mjs` runs this checkout's daemon on its own port with `host_name` "Chris". It opens the dashboard in one headless Chromium and the phone app in a Galaxy-emulated one, through the tailscale-style TLS proxy.
  - Scenarios: `extension` (tab + mic meeting), `native` (Record, with speech from the first moment), `think` (native Think out loud) and `phone` (the phone's own microphone).
  - It checks that words appear live on both screens, a dashboard opened mid-recording catches up, a dropped socket loses and doubles nothing, the final text equals the daemon's, the labels are names, and the recordings are saved as before.
  - It saves timestamped screenshots mid-sentence and at the end to `docs/live-ui/`, and screen recordings and `latency.json` to its work folder.
- **Try it on a running daemon without recording anyone:** `node extension/test/e2e/live-words-demo.mjs` streams a synthetic three-voice meeting (local TTS) as a live-words session in real time. No mic, no speakers, no meeting saved.

## One look, one app: computer, phone, extension
- **Theme (`ui/vx-theme.css`):** the one stylesheet for colours, type and the shared components (cards, buttons, pills, the red recording light, level meters). The dashboard and the phone web app load it from the daemon (`/vx-theme.css`, imported by `ui/styles.css`); `extension/scripts/build.mjs` copies it into `extension/dist/` for the popup, side panel, options, welcome and permission pages (imported by `extension/styles.css`). Surfaces use only the `--vx-*` roles, never a hex.
- **Palette:** the NewDawn.ai design system ND-DS V1.0, from ndai.dev's `colors_and_type.css` (the live site sets `data-theme="dark"`), matching Chris's NewDawn.ai proposals and invoices. Dark by default, ND light paper when the system asks for light.

  | Role | ND-DS token | Hex |
  | --- | --- | --- |
  | page background | dark paper | `#0C0C0B` |
  | cards | dark paper-2 | `#17161A` |
  | raised controls | dark paper-3 | `#1F1D1F` |
  | lines | dark rule | `#2A2723` |
  | text / secondary / muted | ink (dark) | `#EDE7DB` / `#C9C2B3` / `#8B8478` |
  | primary buttons, current page, focus | ember | `#C96F3B` (text on it `#0C0C0B`, as ndai.dev's `.cta--primary`) |
  | links, hover | ember-bright | `#E8844A` |
  | level meters, processing mark | horizon-gold | `#E9C46A` |
  | ok / warn / info | phosphor / amber / signal-cyan | `#6BA86E` / `#B88A2A` / `#6AB8C4` |
  | recording light, Stop, errors | alert | `#A33C2A` (error text on dark: dawn-rose `#D56A7A`) |
  | light theme | paper / paper-2 / ink / ink-3 / rule / ember-deep (links) | `#F5F1EA` / `#EDE7DB` / `#141311` / `#6B6357` / `#C9C2B3` / `#8F4A25` |

  Type: JetBrains Mono (ND-DS) for headings, buttons, labels and timers, system UI for running text; 2 px cards, 4 px controls. Not used: the navy `#1B2A41` / orange `#E8833A` in GoldenGoose's `docs/brand/pme-palette.md` (PME's), and the gold `#ffd60a` of `ndai-badge.svg`, which is drawn in GoldenGoose's own app colours.
- **One mark:** `crates/vx-app/assets/tray/vxscribe-{idle,recording,processing}.svg`; `node scripts/render-icons.mjs` renders the tray pixmaps, the web app icons, the extension icons (`rec*.png` is the red recording mark) and the Android launcher icons from them.
- **Features (computer = dashboard + extension; phone = web app, or the Android app):**

  | Feature | Computer | Phone |
  | --- | --- | --- |
  | Record a browser tab + mic | extension | not possible in a phone browser: Record phone mic, or share the call recording into VX Scribe |
  | Record mic + speaker sound | dashboard, tray | not possible (Android browsers cannot capture other apps); share recordings instead |
  | Mic-only recording | extension Dictation | Record phone mic |
  | Think out loud | dashboard, tray, extension | web app, Android app |
  | Recording light with timer | dashboard, extension (badge + bar), tray (red mark) | web app, Android app |
  | Level meter | dashboard (L/R), extension | web app (mic) |
  | Live transcript | dashboard, extension side panel | web app |
  | Offline / crash-safe recording | extension (IndexedDB spool), daemon (disk) | web app (IndexedDB), Android app (Ogg on disk) |
  | Import a file / share into the app | dashboard Import | Import, Share › VX Scribe (web app), call + Voice Recorder folders (Android app) |
  | Library, meeting page, write-up | dashboard; extension opens it (Library & write-ups, Open) | web app, Android app |
  | Export .md / .txt / summary, Copy transcript | dashboard, extension | web app, Android app |
  | Retry, Upload to Drive, Delete (Drive trash) | dashboard | web app, Android app |
  | Pairing | QR (web app link + Android app link), paired phones list with Unpair | This phone card: paired as, Unpair this phone |
  | Settings, AI keys, Google/Microsoft sign-in | dashboard | read-only summary on This phone (speech-to-text ready, Drive accounts); the keys and tokens never leave the computer |
  | Setup and mic test | dashboard wizard, extension first run | the phone asks for the mic on first Record |
- **Endpoints added for this:** `DELETE /api/devices/{id}` (desktop owner unpairs any phone), `DELETE /api/devices/self` (a phone unpairs itself; a phone cannot unpair another), `GET /api/health` tells a phone its `device_name` and `drive_accounts` (a count), `POST /api/pairing/qr` adds `app_qr_svg` (the `vxscribe://pair` QR for the Android app) when the main QR is the web app link.
- **E2E:** `node test/e2e/unified-ui.mjs` (from `extension/`): the dashboard, a Galaxy-emulated phone over a `tailscale serve`-like HTTPS proxy and the extension against this checkout's daemon, a real Deepgram + notes run; checks the same computed colours on all three, each surface's controls, the phone's recording light and level meter (Chromium's fake mic; the test browsers get no audio server), both QRs, phone Unpair and Download APK. Screenshots and a side-by-side in `docs/unified-ui/`.

## Phone: pairing, and the installable app options
- **Why pairing opens a web page:** with `external_base_url` on `https://` (here `tailscale serve`), the QR holds `https://<host>/#token=<device token>`; the phone camera opens it in Chrome, `ui/app.js` keeps the token in the app's storage and strips it from the address bar. The token is a random 256-bit key (only its SHA-256 is stored on the computer). No Google, Microsoft or other sign-in happens on the phone, and the phone holds no cloud token or AI key. With an `http://` URL (no HTTPS) the QR is `vxscribe://pair?data=…` for the Android app instead; with HTTPS the dashboard shows both QR codes.
- **Ways to have it as an app on Android:**
  1. Installable web app (now): scan the QR, Chrome menu › Install app. Updates with the daemon (network-first service worker). Offline: records, keeps recordings, shows the cached library; uploads when back.
  2. Native Android app (`android/`, builds here): a WebView of the same UI plus a foreground-service recorder (keeps recording with the screen off), Think out loud, and automatic upload of new call and Voice Recorder recordings. Sideloaded from Download APK; updates by installing a newer APK signed with the same key.
  3. Trusted Web Activity (Bubblewrap): the web app in a full-screen Chrome shell; needs the daemon to serve `/.well-known/assetlinks.json` and bakes the tailnet host into the APK. No feature the web app lacks.
  4. Google Play: a paid ($25) developer account and review; not used.
- **Building the APK** (no host SDK; Docker): `docker build -f android/Dockerfile -t vxscribe-apk .`, then run it with the keystore mounted (see `android/README.md`). The local release key is `~/.config/universal-vxscribe/android-release.jks` with its password in `android-release.pass` (both `0600`, never in git). The daemon serves `~/.local/share/universal-vxscribe/vxscribe.apk` (or `android_apk_path`) at `/download/vxscribe.apk`.

## Tray (KDE Plasma)
- `vxscribe serve` registers a StatusNotifierItem (`ksni`) with Status `Active` and Category `ApplicationStatus`; Plasma shows an Active item in the panel, not under the arrow, unless it was moved there by hand in the system tray settings.
- Marks: idle (night tile, ember bars), recording (the red mark: alert-red tile, tall bars) while the daemon's recorder, the extension or a phone records, processing (gold dots) while a recording is transcribed, written up or uploaded. A meeting waiting for a key shows idle; the tooltip says it needs attention.
- Left click opens the dashboard; the menu has Open VX Scribe Dashboard, Start/Stop Recording, Think Out Loud (mic only) and Quit.
- `dbus-run-session -- scripts/tray-check/run.sh WORKDIR target/debug/vxscribe AUDIO.wav` runs it on a private bus with its own watcher (never reaching Plasma) and prints Status, Title, ToolTip, menu and the icon in each state.

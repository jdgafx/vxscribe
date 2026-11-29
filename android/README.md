# VX Scribe — Private Android App (APK)

Private, sideloaded Android shell for the same Universal VXScribe web UI (`ui/`). The WebView
loads the UI from the paired desktop daemon, so UI and API versions always match. The daemon
serves the APK itself at `/download/vxscribe.apk`.

## How it works
- **Pair once, no cloud sign-in on the phone.** On the desktop dashboard, click *Generate Pairing QR*,
  then scan it with the phone camera. That opens `vxscribe://pair?data=...` in the app, which stores
  the desktop URL and a permanent 256-bit token in EncryptedSharedPreferences. The desktop keeps only
  the token's SHA-256 hash. The phone holds no Google, Microsoft or Deepgram credentials.
- **Desktop URL.** The daemon must be reachable on loopback (desktop owner) *and* on Tailscale (phone),
  and the QR needs an explicit phone-reachable URL:
  `vxscribe serve --bind 0.0.0.0:47821 --external-url http://100.118.93.48:47821` (the desktop's
  Tailscale IP), or set `bind_addr` / `external_base_url` in `~/.config/universal-vxscribe/config.json`.
  Pairing refuses to run without that URL. Binding only the Tailscale IP locks the desktop UI out,
  because only loopback callers are trusted without a token.
- **`RecordingForegroundService.kt`** records screen-off audio to Ogg/Opus in app-private storage (Ogg stays playable if the app is killed mid-recording; the next upload run finalizes the `.part` file).
  `PendingUploadWorker` (in `Uploader.kt`) uploads each file to `POST /api/upload`. A file is deleted
  only after the desktop acknowledges it.
- **`CallRecordingWatcher.kt`** is a WorkManager job that runs every 15 minutes while the phone is online.
  It queries MediaStore for new files in Samsung/Android `Recordings/Call`, `Recordings/Voice Recorder` and
  legacy `Call/` folders, and uploads them. Only recordings added **after pairing** are sent, so the
  existing call history is never bulk-uploaded or billed for transcription.

- **Think out loud** on the native recorder too (`window.VxAndroid.startThink()`): the file is named
  `think_<id>_<start>.ogg` and uploads with `X-VX-Kind: think`, so it is written up, not noted.
- **Pairing with an HTTPS desktop:** the dashboard's main QR is then the web app link; scan the second
  QR ("Android app") with the camera, which opens `vxscribe://pair` in this app.

## Build (Docker only, no host Android SDK)
```sh
# One-time: a persistent signing key. Keep it outside the repo; *.jks is git-ignored.
# (Created for Chris on 2026-11-28 with its password in ~/.config/universal-vxscribe/android-release.pass, 0600.)
keytool -genkeypair -v -keystore ~/.config/universal-vxscribe/android-release.jks \
  -alias vxscribe -keyalg RSA -keysize 4096 -validity 36500

# From the repo root:
docker build -f android/Dockerfile -t vxscribe-apk .
read -rs VX_KEYSTORE_PASSWORD && export VX_KEYSTORE_PASSWORD   # or: export VX_KEYSTORE_PASSWORD=$(cat ~/.config/universal-vxscribe/android-release.pass)
docker run --rm \
  -e VX_KEYSTORE_PATH=/keys/android-release.jks -e VX_KEYSTORE_PASSWORD \
  -v ~/.config/universal-vxscribe/android-release.jks:/keys/android-release.jks:ro \
  -v ~/.local/share/universal-vxscribe:/out \
  vxscribe-apk
```
The build writes the APK to `~/.local/share/universal-vxscribe/vxscribe.apk`, the path the daemon
serves by default. Without a keystore, the release build fails at signing instead of producing an
APK that cannot be installed. Always sign with the same key, or Android refuses to update the app.

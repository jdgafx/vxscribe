# Universal VXScribe — Private Android Companion APK

Private, sideloaded Android shell for the same Universal VXScribe web UI (`ui/`). The WebView
loads the UI from the paired desktop daemon, so UI and API versions always match. The daemon
serves the APK itself at `/download/vxscribe.apk`.

## How it works
- **Pair once, no cloud sign-in on the phone.** On the desktop dashboard, click *Generate Pairing QR*,
  then scan it with the phone camera. That opens `vxscribe://pair?data=...` in the app, which stores
  the desktop URL and a permanent 256-bit token in EncryptedSharedPreferences. The desktop keeps only
  the token's SHA-256 hash. The phone holds no Google, Microsoft or Deepgram credentials.
- **Desktop URL.** The QR carries `external_base_url` from the desktop
  `~/.config/universal-vxscribe/config.json`, for example `http://100.118.93.48:47821` (the desktop's
  Tailscale IP). If that setting is missing, pairing refuses to start, and so does any setup where the
  daemon binds to a loopback or `0.0.0.0` address. The daemon must listen where the phone can reach it:
  `vxscribe serve --bind 100.118.93.48:47821`.
- **`RecordingForegroundService.kt`** records screen-off audio to AAC/m4a in app-private storage.
  `PendingUploadWorker` (in `Uploader.kt`) uploads each file to `POST /api/upload`. A file is deleted
  only after the desktop acknowledges it.
- **`CallRecordingWatcher.kt`** is a WorkManager job that runs every 15 minutes while the phone is online.
  It queries MediaStore for new files in Samsung/Android `Recordings/Call`, `Recordings/Voice Recorder` and
  legacy `Call/` folders, and uploads them. Only recordings added **after pairing** are sent, so the
  existing call history is never bulk-uploaded or billed for transcription.

## Build (Docker only, no host Android SDK)
```sh
# One-time: a persistent signing key. Keep it outside the repo; *.jks is git-ignored.
keytool -genkeypair -v -keystore ~/.config/universal-vxscribe/android-release.jks \
  -alias vxscribe -keyalg RSA -keysize 4096 -validity 36500

# From the repo root:
docker build -f android/Dockerfile -t vxscribe-apk .
read -rs VX_KEYSTORE_PASSWORD && export VX_KEYSTORE_PASSWORD
docker run --rm \
  -e VX_KEYSTORE_PATH=/keys/android-release.jks -e VX_KEYSTORE_PASSWORD \
  -v ~/.config/universal-vxscribe/android-release.jks:/keys/android-release.jks:ro \
  -v ~/.local/share/universal-vxscribe:/out \
  vxscribe-apk
```
The build writes the APK to `~/.local/share/universal-vxscribe/vxscribe.apk`, the path the daemon
serves by default. Without a keystore, the release build fails at signing instead of producing an
APK that cannot be installed. Always sign with the same key, or Android refuses to update the app.

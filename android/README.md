# Universal VXScribe — Private Android Companion APK

Private, sideloaded Android wrapper for the exact same Universal VXScribe web UI (`ui/`),
served directly by the desktop `vxscribe` daemon at `/download/vxscribe.apk`.

## Architecture
- **Zero Play Store, Zero Cloud OAuth on Phone:** Pairs once via QR code (`vxscribe://pair?data=...`)
  over private Tailscale/LAN using a permanent 256-bit bearer token stored in Android encrypted prefs.
- **Native Foreground Service Recorder (`RecordingForegroundService.kt`):** Records reliably
  with screen off using Android `FOREGROUND_SERVICE_MICROPHONE` and uploads directly to the desktop server.
- **Auto-Watcher (`CallRecordingWatcher.kt`):** Watches Samsung/Android `Recordings/Call` and
  `Recordings/Voice Recorder` directories for newly saved call/voice recordings and auto-uploads them.
- **Reproducible Docker Build (`Dockerfile`):** Builds a signed APK with zero Android SDK installed on the host.

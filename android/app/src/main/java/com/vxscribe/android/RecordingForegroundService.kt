package com.vxscribe.android

import android.app.Service
import android.content.Intent
import android.os.IBinder

/**
 * Native Android Foreground Service (`FOREGROUND_SERVICE_MICROPHONE`) for reliable
 * screen-off voice/meeting capture and direct chunk/file upload to the paired desktop server.
 *
 * Worker 4 owns full MediaRecorder / AudioRecord + notification channel + authenticated upload.
 */
class RecordingForegroundService : Service() {
    override fun onBind(intent: Intent?): IBinder? = null
}

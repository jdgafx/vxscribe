package com.vxscribe.android

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.media.MediaRecorder
import android.os.Build
import android.os.IBinder
import android.util.Log
import java.io.File
import java.util.UUID

/**
 * Screen-off microphone recording (`FOREGROUND_SERVICE_MICROPHONE`) to Ogg/Opus in app-private
 * storage; on stop the file is queued for [PendingUploadWorker], which deletes it only after
 * the desktop acknowledged the upload. A force-stop or crash leaves a `.part` file that the
 * worker finalizes (see [PendingRecordings.orphans]).
 */
class RecordingForegroundService : Service() {
    private var recorder: MediaRecorder? = null
    private var output: File? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopAndQueueUpload()
        } else {
            val kind = if (intent?.getStringExtra(EXTRA_KIND) == PendingRecordings.KIND_THINK) {
                PendingRecordings.KIND_THINK
            } else {
                PendingRecordings.KIND_RECORD
            }
            start(kind)
        }
        return START_NOT_STICKY
    }

    private fun start(requestedKind: String) {
        // An already-running recording keeps its kind; a second start never converts it.
        val kind = if (recorder != null) activeKind ?: requestedKind else requestedKind
        // startForeground must run on every startForegroundService call, even when already recording.
        startForegroundCompat(buildNotification(kind))
        if (recorder != null) return

        val file = File(
            PendingUploadWorker.pendingDir(this),
            PendingRecordings.partName(UUID.randomUUID(), System.currentTimeMillis(), kind),
        )
        // Marked live before the file exists, so the upload worker never finalizes it mid-recording.
        activeOutput = file
        activeKind = kind
        val r = if (Build.VERSION.SDK_INT >= 31) MediaRecorder(this) else @Suppress("DEPRECATION") MediaRecorder()
        try {
            r.setAudioSource(MediaRecorder.AudioSource.MIC)
            // Ogg (not MP4, whose index is written only at stop) survives a process kill.
            r.setOutputFormat(MediaRecorder.OutputFormat.OGG)
            r.setAudioEncoder(MediaRecorder.AudioEncoder.OPUS)
            r.setAudioSamplingRate(48_000) // an Opus rate; 44.1 kHz is not
            r.setAudioEncodingBitRate(64_000)
            r.setOutputFile(file.absolutePath)
            r.prepare()
            r.start()
        } catch (e: Exception) {
            Log.e("VXScribe", "microphone unavailable", e)
            r.release()
            file.delete()
            activeOutput = null
            activeKind = null
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return
        }
        recorder = r
        output = file
    }

    private fun stopAndQueueUpload() {
        val r = recorder
        val file = output
        recorder = null
        output = null
        if (r != null && file != null) {
            val ok = try {
                r.stop()
                true
            } catch (e: RuntimeException) {
                false // thrown when stopped before any audio was captured
            } finally {
                r.release()
            }
            // `.part` -> `.m4a` only once finalized, so the uploader never sends a half-written file.
            if (ok && file.renameTo(PendingRecordings.finalFile(file))) {
                PendingUploadWorker.enqueue(this)
            } else {
                file.delete()
            }
            activeOutput = null
            activeKind = null
        }
        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    override fun onDestroy() {
        if (recorder != null) stopAndQueueUpload()
        super.onDestroy()
    }

    private fun startForegroundCompat(notification: Notification) {
        if (Build.VERSION.SDK_INT >= 30) {
            startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE)
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    private fun buildNotification(kind: String): Notification {
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Recording", NotificationManager.IMPORTANCE_LOW),
        )
        val stop = PendingIntent.getService(
            this,
            0,
            Intent(this, RecordingForegroundService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL_ID)
            .setContentTitle(
                if (kind == PendingRecordings.KIND_THINK) "VX Scribe: thinking out loud" else "VX Scribe is recording",
            )
            .setSmallIcon(android.R.drawable.ic_btn_speak_now)
            .setOngoing(true)
            .addAction(Notification.Action.Builder(null, "Stop & upload", stop).build())
            .build()
    }

    companion object {
        /** The `.part` file being recorded right now in this process; null after a process death. */
        @Volatile
        var activeOutput: File? = null
            private set

        /** "record" or "think" while recording in this process; null otherwise. */
        @Volatile
        var activeKind: String? = null
            private set

        const val EXTRA_KIND = "com.vxscribe.android.KIND"
        const val ACTION_STOP = "com.vxscribe.android.STOP_RECORDING"
        private const val CHANNEL_ID = "vx-recording"
        private const val NOTIFICATION_ID = 4701
    }
}

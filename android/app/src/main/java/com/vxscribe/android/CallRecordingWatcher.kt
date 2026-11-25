package com.vxscribe.android

import android.content.ContentUris
import android.content.Context
import android.provider.MediaStore
import androidx.work.Constraints
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequest
import androidx.work.PeriodicWorkRequest
import androidx.work.WorkManager
import androidx.work.Worker
import androidx.work.WorkerParameters
import java.util.concurrent.TimeUnit

/**
 * Auto-uploads new Samsung/Android call & voice recordings (`Recordings/Call`,
 * `Recordings/Voice Recorder`, legacy `Call/`). Queries MediaStore rather than FileObserver,
 * which is unreliable on shared storage under scoped storage. Only files added after pairing
 * are sent, so pairing never bulk-uploads (and bills transcription for) the whole call history.
 */
class CallRecordingWatcher(ctx: Context, params: WorkerParameters) : Worker(ctx, params) {
    override fun doWork(): Result {
        val pairing = PairingStore.load(applicationContext) ?: return Result.success()
        val done = applicationContext.getSharedPreferences("vx_uploaded", Context.MODE_PRIVATE)
        val resolver = applicationContext.contentResolver
        val collection = MediaStore.Audio.Media.EXTERNAL_CONTENT_URI
        val projection = arrayOf(
            MediaStore.Audio.Media._ID,
            MediaStore.Audio.Media.DISPLAY_NAME,
            MediaStore.Audio.Media.MIME_TYPE,
            MediaStore.Audio.Media.DATE_MODIFIED,
            MediaStore.Audio.Media.DURATION,
        )
        val path = MediaStore.Audio.Media.RELATIVE_PATH
        val selection = "($path LIKE ? OR $path LIKE ? OR $path LIKE ?) AND " +
            "${MediaStore.Audio.Media.DATE_ADDED} >= ? AND ${MediaStore.Audio.Media.IS_PENDING} = 0"
        val args = arrayOf("Recordings/Call/%", "Recordings/Voice Recorder/%", "Call/%", pairing.pairedAtSec.toString())

        var retry = false
        resolver.query(collection, projection, selection, args, "${MediaStore.Audio.Media.DATE_ADDED} ASC")?.use { c ->
            while (c.moveToNext()) {
                val id = c.getLong(0)
                val key = "media_$id"
                if (done.contains(key)) continue
                val name = c.getString(1) ?: "recording_$id.m4a"
                val uri = ContentUris.withAppendedId(collection, id)
                // The file was last written when the call ended; no duration -> no times sent.
                val endMs = c.getLong(3) * 1000
                val durationMs = if (c.isNull(4)) 0L else c.getLong(4)
                val startMs = if (endMs > 0 && durationMs > 0) endMs - durationMs else null
                val body = Uploader.contentBody(resolver, uri, c.getString(2))
                when (Uploader.upload(pairing, name, body, "media:$id", startMs, endMs.takeIf { startMs != null })) {
                    UploadResult.OK, UploadResult.REJECTED -> done.edit().putBoolean(key, true).apply()
                    UploadResult.RETRY -> retry = true
                    UploadResult.UNAUTHORIZED -> return Result.failure()
                }
            }
        }
        return if (retry) Result.retry() else Result.success()
    }

    companion object {
        /** shortcut: 15-minute periodic scan (WorkManager minimum); add a content-URI trigger if latency matters. */
        fun schedule(ctx: Context) {
            val online = Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build()
            val wm = WorkManager.getInstance(ctx)
            wm.enqueueUniquePeriodicWork(
                "vx-call-watch",
                ExistingPeriodicWorkPolicy.KEEP,
                PeriodicWorkRequest.Builder(CallRecordingWatcher::class.java, 15, TimeUnit.MINUTES).setConstraints(online).build(),
            )
            wm.enqueueUniqueWork(
                "vx-call-watch-now",
                ExistingWorkPolicy.KEEP,
                OneTimeWorkRequest.Builder(CallRecordingWatcher::class.java).setConstraints(online).build(),
            )
        }
    }
}

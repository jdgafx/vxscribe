package com.vxscribe.android

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import android.util.Log
import androidx.work.Constraints
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequest
import androidx.work.WorkManager
import androidx.work.Worker
import androidx.work.WorkerParameters
import java.io.File
import java.util.concurrent.TimeUnit
import okhttp3.MediaType.Companion.toMediaTypeOrNull
import okhttp3.MultipartBody
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody
import okhttp3.RequestBody.Companion.asRequestBody
import okio.BufferedSink
import okio.source

enum class UploadResult { OK, RETRY, REJECTED, UNAUTHORIZED }

/** Bearer-authenticated multipart upload to the paired desktop `POST /api/upload`. */
object Uploader {
    private val client = OkHttpClient.Builder()
        .connectTimeout(15, TimeUnit.SECONDS)
        .writeTimeout(5, TimeUnit.MINUTES)
        .readTimeout(5, TimeUnit.MINUTES)
        .build()

    /**
     * [idempotencyKey] must be the same on every retry of one recording, so a retry whose first
     * attempt reached the desktop (but whose response was lost) does not create a second meeting.
     */
    fun upload(
        pairing: Pairing,
        fileName: String,
        body: RequestBody,
        idempotencyKey: String,
        startMs: Long? = null,
        endMs: Long? = null,
        think: Boolean = false,
    ): UploadResult {
        val multipart = MultipartBody.Builder()
            .setType(MultipartBody.FORM)
            .addFormDataPart("file", fileName, body)
            .build()
        val request = Request.Builder()
            .url("${pairing.server}/api/upload")
            .header("Authorization", "Bearer ${pairing.token}")
            .header("Idempotency-Key", idempotencyKey)
            .apply {
                // When the call happened, so the desktop matches it to the right calendar event.
                if (startMs != null && endMs != null) {
                    header("X-Recording-Start", startMs.toString())
                    header("X-Recording-End", endMs.toString())
                }
                // Think out loud: the desktop files it as a thought, not as an ordinary recording.
                if (think) header("X-VX-Kind", "think")
            }
            .post(multipart)
            .build()
        return try {
            client.newCall(request).execute().use { res ->
                when {
                    res.isSuccessful -> UploadResult.OK
                    res.code == 401 -> UploadResult.UNAUTHORIZED
                    res.code == 409 -> UploadResult.RETRY // the same upload is still being received
                    res.code in 400..499 -> UploadResult.REJECTED
                    else -> UploadResult.RETRY
                }
            }
        } catch (e: java.io.IOException) {
            // Desktop asleep or phone off the tailnet: WorkManager retries with backoff.
            Log.i("VXScribe", "upload deferred: ${e.message}")
            UploadResult.RETRY
        }
    }

    fun contentBody(resolver: ContentResolver, uri: Uri, mime: String?): RequestBody = object : RequestBody() {
        override fun contentType() = mime?.toMediaTypeOrNull()
        override fun writeTo(sink: BufferedSink) {
            val input = resolver.openInputStream(uri) ?: throw java.io.IOException("cannot open $uri")
            input.source().use { sink.writeAll(it) }
        }
    }
}

/**
 * Uploads phone-made recordings from `filesDir/recordings`; a file is deleted only after the
 * desktop acknowledged it (2xx), and a rejected file is kept as `.rejected` for manual recovery.
 */
class PendingUploadWorker(ctx: Context, params: WorkerParameters) : Worker(ctx, params) {
    override fun doWork(): Result {
        val pairing = PairingStore.load(applicationContext) ?: return Result.failure()
        val dir = pendingDir(applicationContext)
        // A killed recording: Ogg plays up to its last page. A legacy MP4 `.part` has no index and
        // is sent anyway: the desktop keeps it and says on the meeting that it was cut off.
        for (part in PendingRecordings.orphans(dir.listFiles().orEmpty().toList(), RecordingForegroundService.activeOutput)) {
            if (!part.renameTo(PendingRecordings.finalFile(part))) Log.w("VXScribe", "cannot finalize ${part.name}")
        }
        var retry = false
        for (file in dir.listFiles().orEmpty().filter(PendingRecordings::isUploadable)) {
            val up = PendingRecordings.upload(file)
            val mime = if (file.extension == "ogg") "audio/ogg" else "audio/mp4"
            val body = file.asRequestBody(mime.toMediaTypeOrNull())
            when (Uploader.upload(pairing, up.displayName, body, up.key, up.startMs, up.endMs, up.think)) {
                UploadResult.OK -> file.delete()
                UploadResult.REJECTED -> file.renameTo(File(file.path + ".rejected"))
                UploadResult.RETRY -> retry = true
                UploadResult.UNAUTHORIZED -> return Result.failure()
            }
        }
        return if (retry) Result.retry() else Result.success()
    }

    companion object {
        fun pendingDir(ctx: Context) = File(ctx.filesDir, "recordings").apply { mkdirs() }

        fun enqueue(ctx: Context) {
            val request = OneTimeWorkRequest.Builder(PendingUploadWorker::class.java)
                .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build())
                .build()
            // APPEND so a file finished mid-upload is picked up by the next run, not dropped.
            WorkManager.getInstance(ctx)
                .enqueueUniqueWork("vx-pending-upload", ExistingWorkPolicy.APPEND_OR_REPLACE, request)
        }
    }
}

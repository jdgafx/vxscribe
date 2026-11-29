package com.vxscribe.android

import java.io.File
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.UUID

/**
 * Names and crash reconciliation for app-made recordings in `filesDir/recordings`. Free of
 * Android APIs so the JVM unit tests cover it.
 */
object PendingRecordings {
    private val NAME = Regex("""(rec|think)_([0-9a-f-]{36})_(\d+)\.(ogg|m4a)""")

    const val KIND_RECORD = "record"
    const val KIND_THINK = "think"

    /**
     * Ogg/Opus is written page by page, so a killed recording is still playable up to its last page.
     * The kind is part of the name so it survives a process kill: `think_` files are Think out loud.
     */
    fun partName(id: UUID, startMs: Long, kind: String = KIND_RECORD): String {
        val prefix = if (kind == KIND_THINK) "think" else "rec"
        return "${prefix}_${id}_$startMs.ogg.part"
    }

    /** `.part` files no live recording is writing: the process was killed mid-recording. */
    fun orphans(files: List<File>, active: File?): List<File> =
        files.filter { it.name.endsWith(".part") && it.absoluteFile != active?.absoluteFile }

    fun finalFile(part: File) = File(part.path.removeSuffix(".part"))

    fun isUploadable(file: File) = file.extension == "ogg" || file.extension == "m4a"

    data class Upload(val displayName: String, val key: String, val startMs: Long?, val endMs: Long?, val think: Boolean = false)

    fun upload(file: File): Upload {
        val m = NAME.matchEntire(file.name)
            // Legacy name from before per-recording ids: keep its old key so a retry still matches.
            ?: return Upload(
                file.name,
                "file:" + file.name.replace(Regex("[^A-Za-z0-9._-]"), "_").take(150) + ":" + file.length(),
                null,
                null,
            )
        val (prefix, id, start, ext) = m.destructured
        val think = prefix == "think"
        val stamp = SimpleDateFormat("yyyy-MM-dd HH-mm-ss", Locale.US).format(Date(start.toLong()))
        // The last write is when the recording stopped (or was killed).
        val end = file.lastModified().takeIf { it >= start.toLong() }
        val title = if (think) "Think out loud" else "Phone recording"
        return Upload("$title $stamp.$ext", "rec:$id", start.toLong(), end, think)
    }
}

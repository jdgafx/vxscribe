package com.vxscribe.android

import java.io.File

/**
 * Auto-watcher for Samsung & Android stock recording folders:
 * - `/storage/emulated/0/Recordings/Call`
 * - `/storage/emulated/0/Recordings/Voice Recorder`
 * - `/storage/emulated/0/Call`
 *
 * Worker 4 owns `FileObserver` + `MediaStore` deduplication and automatic Bearer-authenticated
 * upload to the paired desktop VXScribe server.
 */
class CallRecordingWatcher(
    private val directories: List<File> = listOf(
        File("/storage/emulated/0/Recordings/Call"),
        File("/storage/emulated/0/Recordings/Voice Recorder"),
        File("/storage/emulated/0/Call"),
    )
) {
    fun watchedDirectories(): List<File> = directories
}

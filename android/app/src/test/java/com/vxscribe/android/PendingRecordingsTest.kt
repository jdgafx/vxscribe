package com.vxscribe.android

import java.io.File
import java.nio.file.Files
import java.util.UUID
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PendingRecordingsTest {
    private val dir: File = Files.createTempDirectory("vx-pending").toFile()

    private fun file(name: String, bytes: Int = 4) = File(dir, name).apply { writeBytes(ByteArray(bytes)) }

    @Test
    fun aKilledRecordingIsFinalizedButTheLiveOneIsLeftAlone() {
        val killed = file(PendingRecordings.partName(UUID.randomUUID(), 1_700_000_000_000))
        val live = file(PendingRecordings.partName(UUID.randomUUID(), 1_700_000_100_000))
        val legacy = file("Phone recording 2026-01-01 10-00-00.m4a.part")
        val done = file("rec_${UUID.randomUUID()}_1.ogg")
        val files = listOf(killed, live, legacy, done)

        assertEquals(setOf(killed, legacy), PendingRecordings.orphans(files, active = live).toSet())
        // After a process death nothing is live: every `.part` is finalized and uploaded.
        assertEquals(setOf(killed, live, legacy), PendingRecordings.orphans(files, active = null).toSet())
        val final = PendingRecordings.finalFile(killed)
        assertTrue(final.name.endsWith(".ogg") && PendingRecordings.isUploadable(final))
        assertTrue(PendingRecordings.isUploadable(PendingRecordings.finalFile(legacy)))
        assertTrue(!PendingRecordings.isUploadable(killed) && !PendingRecordings.isUploadable(File("x.ogg.rejected")))
    }

    @Test
    fun twoRecordingsNeverShareAKeyAndARetryAlwaysDoes() {
        val start = 1_700_000_000_000
        // Same start second and the same length: only the per-recording id tells them apart.
        val a = file(PendingRecordings.partName(UUID.randomUUID(), start).removeSuffix(".part"))
        val b = file(PendingRecordings.partName(UUID.randomUUID(), start).removeSuffix(".part"))
        val upA = PendingRecordings.upload(a)
        assertNotEquals(upA.key, PendingRecordings.upload(b).key)
        assertEquals(upA.key, PendingRecordings.upload(a).key)
        // The id stays out of the title the desktop shows.
        assertTrue(upA.displayName.matches(Regex("""Phone recording \d{4}-\d\d-\d\d \d\d-\d\d-\d\d\.ogg""")))
        assertEquals(start, upA.startMs)
        a.setLastModified(start + 90_000)
        assertEquals(start + 90_000, PendingRecordings.upload(a).endMs)
    }

    @Test
    fun aLegacyFileKeepsItsOldKeyAndSendsNoTimes() {
        val legacy = file("Phone recording 2026-01-01 10-00-00.m4a", bytes = 9)
        val up = PendingRecordings.upload(legacy)
        assertEquals("file:Phone_recording_2026-01-01_10-00-00.m4a:9", up.key)
        assertEquals(legacy.name, up.displayName)
        assertNull(up.startMs)
    }

    @Test
    fun aThinkPartNameRoundTrips() {
        val id = UUID.randomUUID()
        val start = 1_700_000_000_000
        val name = PendingRecordings.partName(id, start, PendingRecordings.KIND_THINK)
        assertEquals("think_${id}_$start.ogg.part", name)
        val part = file(name)
        val live = file(PendingRecordings.partName(UUID.randomUUID(), start))
        assertEquals(listOf(part), PendingRecordings.orphans(listOf(part, live), active = live))
        val final = PendingRecordings.finalFile(part)
        assertEquals("think_${id}_$start.ogg", final.name)
        assertTrue(PendingRecordings.isUploadable(final) && !PendingRecordings.isUploadable(part))

        final.writeBytes(ByteArray(4))
        val up = PendingRecordings.upload(final)
        assertTrue(up.think)
        assertEquals("rec:$id", up.key)
        assertEquals(start, up.startMs)
        assertTrue(up.displayName.matches(Regex("""Think out loud \d{4}-\d\d-\d\d \d\d-\d\d-\d\d\.ogg""")))
    }

    @Test
    fun anOrdinaryRecordingIsNotThink() {
        val id = UUID.randomUUID()
        assertEquals("rec_${id}_5.ogg.part", PendingRecordings.partName(id, 5))
        assertEquals(PendingRecordings.partName(id, 5), PendingRecordings.partName(id, 5, PendingRecordings.KIND_RECORD))
        val up = PendingRecordings.upload(file("rec_${id}_1700000000000.m4a"))
        assertTrue(!up.think)
        assertEquals("rec:$id", up.key)
        assertTrue(up.displayName.startsWith("Phone recording "))
        assertTrue(!PendingRecordings.upload(file("Phone recording 2026-01-01 10-00-00.m4a")).think)
    }
}

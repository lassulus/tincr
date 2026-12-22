package io.github.tincr

import java.nio.file.Files
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class DaemonLogTest {
    @Test
    fun rotatesAndTails() {
        val dir = Files.createTempDirectory("daemonlog").toFile()
        val log = DaemonLog(dir, maxBytes = 100)
        repeat(50) { log.append("line $it") }
        assertTrue(log.file.length() <= 100 + 30)
        assertTrue(dir.resolve("tincd.log.1").isFile)
        val time = Regex("""\d\d-\d\d \d\d:\d\d:\d\d """)
        assertEquals(listOf("line 48", "line 49"), log.tail(2).lines().map { it.replaceFirst(time, "") })
        assertEquals("line 49", DaemonLog(dir).tail(5, maxBytes = 30).replaceFirst(time, ""))
        dir.deleteRecursively()
    }

    // tincd keeps printing while its network dir is deleted (re-join, tests).
    @Test
    fun appendAfterDirRemovedDoesNotThrow() {
        val dir = Files.createTempDirectory("daemonlog").toFile()
        val log = DaemonLog(dir)
        dir.deleteRecursively()
        log.append("late line")
        assertFalse(dir.exists())
    }
}

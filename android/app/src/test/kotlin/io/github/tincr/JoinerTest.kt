package io.github.tincr

import io.github.tincr.ui.JoinError
import io.github.tincr.ui.JoinState
import io.github.tincr.ui.JoinStep
import java.io.File
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

// Against shell scripts in place of tinc.
class JoinerTest {
    @get:Rule
    val folder = TemporaryFolder()

    private val dir by lazy { File(folder.root, "default") }
    private val tmp by lazy { File(folder.root, "default.join") }
    private val link = "tinc://join/h:1/" + "A".repeat(48)
    private var online = true

    // $3 is the directory tinc writes to.
    private val receive = """
        printf 'Name = phone\nIfconfig = 10.0.0.2/24\n' > "$3/invitation-data"
        echo 'Name = phone' > "$3/tinc.conf"
    """

    private fun joiner(script: String): Joiner {
        val tinc = File(folder.root, "tinc")
        tinc.writeText("#!/bin/sh\n" + script.trimIndent())
        tinc.setExecutable(true)
        return Joiner(dir, tinc) { online }
    }

    private fun Joiner.await(what: (JoinState) -> Boolean): JoinState =
        runBlocking { withTimeout(10_000) { state.first(what) } }

    private fun Joiner.fail(): JoinError {
        open(link)
        start()
        return await { it.step == JoinStep.IDLE }.error!!
    }

    @Test
    fun oneJoinAtATime() {
        val go = File(folder.root, "go")
        val j = joiner("echo run >> $go.runs; until [ -e $go ]; do sleep 0.1; done\n$receive")
        j.open(link)
        j.start()
        j.start()
        j.open("tinc://join/other/" + "B".repeat(48))
        assertEquals(link, j.state.value.link)

        go.createNewFile()
        assertEquals(JoinState(joined = true), j.await { it.step == JoinStep.IDLE })
        assertEquals("run\n", File("$go.runs").readText())
        assertEquals("address 10.0.0.2/24\n", File(dir, "vpn.conf").readText())
    }

    @Test
    fun cancelDoesNotLoseACompleteJoin() {
        val j = joiner("$receive\nexec sleep 60")
        j.open(link)
        j.start()
        while (!File(tmp, "tinc.conf").isFile) Thread.sleep(10)
        j.cancel()
        assertEquals(JoinState(joined = true), j.await { it.step == JoinStep.IDLE })
    }

    @Test
    fun cancelKeepsTheLink() {
        val j = joiner("exec sleep 60")
        j.open(link)
        j.start()
        j.cancel()
        assertEquals(JoinState(open = true, link = link), j.await { it.step == JoinStep.IDLE })
    }

    @Test
    fun statusTellsTheErrorsApart() {
        assertEquals(JoinError.REFUSED, joiner("exit 3").fail().text)
        assertEquals(JoinError.UNREACHABLE, joiner("exit 2").fail().text)
        online = false
        assertEquals(JoinError.OFFLINE, joiner("exit 2").fail().text)
        val other = joiner("echo 'disk full' >&2; exit 1").fail()
        assertEquals(JoinError.FAILED to "disk full", other.text to other.details)
        val long = joiner("seq 100000 >&2; echo refused >&2; exit 3").fail().details
        assertTrue("${long.length}", long.length <= 4096 && long.endsWith("\nrefused"))
    }

    @Test
    fun onlyTheSameLinkContinuesAnUnfinishedJoin() {
        val script = """
            [ ! -e "$3/key" ] || echo again
            touch "$3/key"
            exit 1
        """
        assertEquals("", joiner(script).fail().details)
        // The app was closed in between.
        val j = joiner(script)
        assertEquals(link, j.state.value.link)
        assertEquals("again", j.fail().details)
        j.open(link.replace('A', 'B'))
        j.start()
        assertEquals("", j.await { it.step == JoinStep.IDLE }.error!!.details)
    }

    @Test
    fun receivedConfigSurvivesTheAppsDeath() {
        tmp.mkdirs()
        ProcessBuilder("sh", "-c", receive, "tinc", "", "", tmp.path).start().waitFor()

        assertTrue(joiner("exit 1").await { it.step == JoinStep.IDLE }.joined)
        assertTrue(File(dir, "vpn.conf").isFile)
    }
}

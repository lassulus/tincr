package io.github.tincr

import io.github.tincr.ui.JoinError
import io.github.tincr.ui.JoinState
import io.github.tincr.ui.JoinStep
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

// Against shell scripts in place of tincd.
class JoinerTest {
    @get:Rule
    val folder = TemporaryFolder()

    private val dir by lazy { File(folder.root, "default") }
    private val tmp by lazy { File(folder.root, "default.join") }
    private val link = "tinc://join/h:1/" + "A".repeat(48)
    private var online = true

    // What was in place when the VPN had to stop.
    private val stops = mutableListOf<String?>()

    private var whileStopped = {}

    private fun File.readTextOrNull() = if (isFile) readText() else null

    // $4 is the directory it writes to.
    private val receive = """
        printf 'Name = phone\nIfconfig = 10.0.0.2/24\n' > "$4/invitation-data"
        echo 'Name = phone' > "$4/tinc.conf"
    """

    private fun joiner(script: String): Joiner {
        val tincd = File(folder.root, "tincd")
        tincd.writeText("#!/bin/sh\n" + script.trimIndent())
        tincd.setExecutable(true)
        return Joiner(dir, tincd, { online }) { change ->
            stops += File(dir, "tinc.conf").readTextOrNull()
            whileStopped()
            change()
        }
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
        assertEquals(R.string.join_refused, joiner("exit 3").fail().text)
        assertEquals(R.string.join_unreachable, joiner("exit 2").fail().text)
        online = false
        assertEquals(R.string.join_offline, joiner("exit 2").fail().text)
        val other = joiner("echo 'disk full' >&2; exit 1").fail()
        assertEquals(R.string.join_failed to "disk full", other.text to other.details)
        val long = joiner("seq 100000 >&2; echo refused >&2; exit 3").fail().details
        assertTrue("${long.length}", long.length <= 4096 && long.endsWith("\nrefused"))
    }

    @Test
    fun onlyTheSameLinkContinuesAnUnfinishedJoin() {
        val script = """
            [ ! -e "$4/key" ] || echo again
            touch "$4/key"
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
        ProcessBuilder("sh", "-c", receive, "tincd", "", "", "", tmp.path).start().waitFor()

        assertTrue(joiner("exit 1").await { it.step == JoinStep.IDLE }.joined)
        assertTrue(File(dir, "vpn.conf").isFile)
    }

    @Test
    fun theOldNetworkStaysUntilTheNewOneIsThere() {
        dir.mkdirs()
        File(dir, "tinc.conf").writeText("old")
        assertEquals(R.string.join_refused, joiner("exit 3").fail().text)
        assertEquals("old", File(dir, "tinc.conf").readText())
        assertEquals(emptyList<String>(), stops)

        val j = joiner(receive)
        j.start()
        assertEquals(JoinState(joined = true), j.await { it.step == JoinStep.IDLE })
        assertEquals(listOf<String?>("old"), stops)
        assertEquals("address 10.0.0.2/24\n", File(dir, "vpn.conf").readText())

        j.leave()
        assertEquals(JoinState(), j.await { it.step == JoinStep.IDLE })
        assertEquals(emptyList<File>(), folder.root.listFiles()!!.filter { it.name.startsWith("default") })
    }

    @Test
    fun leavingThatFailsSaysSo() {
        dir.mkdirs()
        File(dir, "tinc.conf").writeText("old")
        val j = joiner("exit 1")
        File(folder.root, "default.old/x").mkdirs()
        j.leave()
        val end = j.await { it.step == JoinStep.IDLE }
        assertEquals(true to R.string.not_left, end.joined to end.error?.text)
    }

    @Test
    fun aChangeThatFailsPutsTheOldNetworkBack() {
        dir.mkdirs()
        File(dir, "tinc.conf").writeText("old")
        whileStopped = { tmp.deleteRecursively() }
        assertEquals(R.string.join_failed, joiner(receive).fail().text)
        assertEquals("old", File(dir, "tinc.conf").readText())
    }

    @Test
    fun theKeyOfALeftNetworkIsGoneAfterADeath() {
        val old = File(folder.root, "default.old").apply { mkdirs() }
        File(old, "ed25519_key.priv").writeText("secret")
        joiner("exit 1")
        assertFalse(old.exists())
    }

    @Test
    fun theLinkOfAJoinComesBackOnlyIfItIsNotOver() {
        joiner("exit 1").fail()
        val unfinished = joiner(receive)
        unfinished.restore(null)
        assertEquals(JoinState(open = true, link = link), unfinished.state.value)
        unfinished.start()
        unfinished.await { it.joined }

        val finished = joiner("exit 1")
        finished.restore(null)
        assertEquals(JoinState(joined = true), finished.state.value)
    }

    @Test
    fun aCompleteJoinIsNotLostIfItCannotTakeItsPlace() {
        val j = joiner(receive)
        whileStopped = { throw IOException() }
        assertEquals(R.string.join_failed, j.fail().text)
        whileStopped = {}
        File(folder.root, "tincd").writeText("#!/bin/sh\nexit 3")
        j.start()
        assertTrue(j.await { it.step == JoinStep.IDLE }.joined)
    }

    private val config = mapOf(
        "phone/tinc.conf" to "Name = phone\nDeviceType = tun\nConnectTo = gate",
        "phone/vpn.conf" to "address 10.0.0.2/24\n",
        "phone/ed25519_key.priv" to "secret",
        "phone/hosts/gate" to "Address = example.org\n",
    )

    private fun zip(files: Map<String, String>): ByteArray {
        val zip = ByteArrayOutputStream()
        ZipOutputStream(zip).use {
            for ((name, text) in files) {
                it.putNextEntry(ZipEntry(name))
                it.write(text.toByteArray())
            }
        }
        return zip.toByteArray()
    }

    private fun Joiner.import(files: Map<String, String>): JoinState {
        val zip = zip(files)
        import { ByteArrayInputStream(zip) }
        return await { it.step == JoinStep.IDLE }
    }

    @Test
    fun importTakesOnlyTheConfig() {
        dir.mkdirs()
        File(dir, "tinc.conf").writeText("old")
        val more = mapOf("phone/tinc-up" to "", "phone/hosts/gate-up" to "", "phone/hosts/../../../evil" to "", "other/tinc.conf" to "")
        assertEquals(JoinState(joined = true), joiner("exit 1").import(config + more))
        assertEquals(listOf<String?>("old"), stops)
        assertEquals("Name = phone\nConnectTo = gate\nDeviceType = fd\nDevice = @tincr-tun\n", File(dir, "tinc.conf").readText())
        assertEquals(
            setOf("tinc.conf", "vpn.conf", "ed25519_key.priv", "hosts/gate"),
            dir.walk().filter { it.isFile }.map { it.relativeTo(dir).path }.toSet(),
        )
        assertEquals(setOf("default", "tincd"), folder.root.list()!!.toSet())
    }

    @Test
    fun aFileThatIsNoConfigChangesNothing() {
        dir.mkdirs()
        File(dir, "tinc.conf").writeText("old")
        val j = joiner("exit 1")
        assertEquals("The zip has no tinc.conf.", j.import(emptyMap()).error!!.details)
        assertEquals("The zip is too large.", j.import(config + ("phone/hosts/big" to "#".repeat(9 shl 20))).error!!.details)
        assertEquals("tinc.conf has no usable Name.", j.import(config + ("phone/tinc.conf" to "Name = \$HOST")).error!!.details)
        for (line in listOf("address 10.0.0.2/33", "route 10.0.0.1/24", "dns gate", "dns ::ffff:10.0.0.53", "mtu -1")) {
            val error = j.import(config + ("phone/vpn.conf" to "address 10.0.0.2/24\ndomain mesh\ndns 10.0.0.53\n$line")).error!!
            assertEquals("vpn.conf has an unusable $line.", error.details)
        }
        val dns = "address 10.0.0.2/24\ndomain mesh\ndns 10.0.0.53\ndns fd00::53\n"
        assertEquals(
            "vpn.conf has an unusable second dns 10.0.0.54.",
            j.import(config + ("phone/vpn.conf" to "${dns}dns 10.0.0.54")).error!!.details,
        )
        val badName = zip(mapOf("é" to "")).map { if (it == 0xC3.toByte()) -1 else it }.toByteArray()
        j.import { ByteArrayInputStream(badName) }
        assertEquals(R.string.import_failed, j.await { it.step == JoinStep.IDLE }.error!!.text)
        for (missing in listOf("tinc.conf", "vpn.conf", "ed25519_key.priv")) {
            val error = j.import(config - "phone/$missing").error!!
            assertEquals(R.string.import_failed, error.text)
            assertTrue(error.details, missing in error.details)
        }
        assertEquals("old", File(dir, "tinc.conf").readText())
        assertEquals(setOf("default", "tincd"), folder.root.list()!!.toSet())
    }

    @Test
    fun importDropsWhatTheAppSets() {
        val unsafe = "proxy=exec id\nDevice = x\nEd25519PrivateKeyFile = /x\nEd25519PublicKeyFile = /x\nDNSForward = 10.0.0.9\nDNSAddress = 10.0.0.8\nDNSSuffix = x\n"
        val own = "\uFEFFDeviceType = dummy\n${unsafe}Subnet = 10.0.0.2\n"
        joiner("exit 1").import(config + mapOf("phone/tinc.conf" to "Name = phone\n$unsafe", "phone/hosts/phone" to own))
        assertEquals("Name = phone\nDeviceType = fd\nDevice = @tincr-tun\n", File(dir, "tinc.conf").readText())
        assertEquals("Subnet = 10.0.0.2\n", File(dir, "hosts/phone").readText())

        // tincd skips the first name.
        val decoy = "-----BEGIN X-----\nName = decoy\n-----END X-----\nName = phone\n"
        joiner("exit 1").import(config + mapOf("phone/tinc.conf" to decoy, "phone/hosts/phone" to own))
        assertEquals("Subnet = 10.0.0.2\n", File(dir, "hosts/phone").readText())
        assertEquals("Address = example.org\n", File(dir, "hosts/gate").readText())
    }

    @Test
    fun aCancelledImportChangesNothing() {
        dir.mkdirs()
        File(dir, "tinc.conf").writeText("old")
        val j = joiner("exit 1")
        val zip = zip(config)
        j.import {
            j.cancel()
            ByteArrayInputStream(zip)
        }
        assertEquals(JoinState(joined = true), j.await { it.step == JoinStep.IDLE })
        assertEquals("old", File(dir, "tinc.conf").readText())
        assertEquals(emptyList<String?>(), stops)
    }

    @Test
    fun anImportOutlivesARestart() {
        // Received, but not usable yet.
        tmp.mkdirs()
        File(tmp, "invitation-data").mkdirs()
        File(tmp, "tinc.conf").writeText("Name = phone\n")
        val j = joiner("exit 1")
        j.await { it.step == JoinStep.IDLE }
        j.import(config)
        assertFalse(tmp.exists())
        assertEquals(JoinState(joined = true), joiner("exit 1").state.value)
    }

    @Test
    fun theOldNetworkIsBackIfTheAppDiedDuringAnImport() {
        for (name in listOf("default.old", "default.import")) {
            File(folder.root, name).mkdirs()
            File(folder.root, "$name/tinc.conf").writeText(name)
        }
        assertEquals(JoinState(joined = true), joiner("exit 1").state.value)
        assertEquals("default.old", File(dir, "tinc.conf").readText())
        assertEquals(setOf("default", "tincd"), folder.root.list()!!.toSet())
    }
}

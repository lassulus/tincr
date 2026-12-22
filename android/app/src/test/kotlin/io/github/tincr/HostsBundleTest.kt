package io.github.tincr

import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.nio.file.Files
import java.util.concurrent.CopyOnWriteArrayList
import java.util.zip.GZIPOutputStream
import kotlin.concurrent.thread
import org.junit.Assert.assertEquals
import org.junit.Assert.assertThrows
import org.junit.Test

class HostsBundleTest {
    private val dir = Files.createTempDirectory("bundle").toFile().apply {
        File(this, "tinc.conf").writeText("Name = phone\n")
        File(this, "hosts").mkdirs()
        for (name in listOf("phone", "gate", "gone")) File(this, "hosts/$name").writeText("old $name")
        File(this, "hosts/gate").setLastModified(1_000_000)
    }

    private fun hosts() = File(dir, "hosts").listFiles()!!.associate { it.name to it.readText() }

    private fun entry(name: String, body: String, type: Char = '0') = ByteArray(512).also {
        name.toByteArray().copyInto(it, 0)
        String.format("%011o", body.length).toByteArray().copyInto(it, 124)
        it[156] = type.code.toByte()
    } + body.toByteArray() + ByteArray((512 - body.length % 512) % 512)

    private fun tgz(vararg entries: ByteArray): ByteArray = ByteArrayOutputStream().also { out ->
        GZIPOutputStream(out).use { gz ->
            entries.forEach(gz::write)
            gz.write(ByteArray(1024))
        }
    }.toByteArray()

    private val bundle = tgz(
        entry("./", "", '5'),
        entry("./gate", "old gate"),
        entry("./new", "new"),
        entry("./phone", "from the bundle"),
    )

    @Test
    fun hostsFollowTheBundle() {
        HostsBundle.sync(dir, HostsBundle.read(bundle.inputStream()))
        // Our own file may have a key the bundle does not have yet.
        assertEquals(mapOf("phone" to "old phone", "gate" to "old gate", "new" to "new"), hosts())
        // A newer file would make tincd drop its connection to gate.
        assertEquals(1_000_000, File(dir, "hosts/gate").lastModified())
    }

    @Test
    fun badBundlesChangeNothing() {
        val before = hosts()
        val phone = entry("phone", "x")
        for (bad in listOf(
            tgz(),
            tgz(entry("gate", "a bundle of another network")),
            tgz(phone, entry("../tinc.conf", "x")),
            tgz(phone, entry("sub/gate", "x")),
            tgz(phone, entry("link", "", '2')),
            tgz(phone, entry("gate", "").also { "-0000000001".toByteArray().copyInto(it, 124) }),
            bundle.copyOf(bundle.size / 2),
            // Only the checksum is wrong.
            bundle.copyOf().also { it[it.size - 8]++ },
            "<html>".toByteArray(),
        )) {
            assertThrows(IOException::class.java) { HostsBundle.sync(dir, HostsBundle.read(bad.inputStream())) }
        }
        assertEquals(before, hosts())
    }

    @Test
    fun aBundleMustKeepANodeToConnectTo() {
        val before = hosts()
        val bundle = mapOf("phone" to "x".toByteArray(), "new" to "new".toByteArray())
        val conf = File(dir, "tinc.conf").apply { appendText("ConnectTo = gone\nConnectTo = gate\n") }
        assertThrows(IOException::class.java) { HostsBundle.sync(dir, bundle) }
        assertEquals(before, hosts())
        HostsBundle.sync(dir, bundle + ("gate" to "old gate".toByteArray()))
        assertEquals(setOf("phone", "gate", "new"), hosts().keys)
        // Others may connect to a phone without ConnectTo.
        conf.writeText("Name = phone\n")
        HostsBundle.sync(dir, bundle)
        assertEquals(setOf("phone", "new"), hosts().keys)
    }

    @Test
    fun pullsUntilTincdHasTheFiles() {
        val asked = CopyOnWriteArrayList<String?>()
        ServerSocket(0, 1, InetAddress.getLoopbackAddress()).use { server ->
            thread(isDaemon = true) {
                repeat(3) { server.accept().use { answer(it, asked) } }
            }
            val url = "http://127.0.0.1:${server.localPort}/"
            File(dir, "vpn.conf").writeText("bundle $url\n")
            assertThrows(IOException::class.java) { HostsBundle.pull(dir, url) { throw IOException() } }
            var applied = 0
            repeat(2) { HostsBundle.pull(dir, url) { applied++ } }
            assertEquals(1, applied)
        }
        assertEquals(listOf(null, null, "v1"), asked)
    }

    @Test
    fun aBundleOfThePreviousNetworkIsDropped() {
        ServerSocket(0, 1, InetAddress.getLoopbackAddress()).use { server ->
            val url = "http://127.0.0.1:${server.localPort}/"
            val conf = File(dir, "vpn.conf").apply { writeText("bundle $url\n") }
            thread(isDaemon = true) {
                server.accept().use {
                    conf.writeText("bundle https://example.org/\n")
                    answer(it, CopyOnWriteArrayList())
                }
            }
            val before = hosts()
            assertThrows(IOException::class.java) { HostsBundle.pull(dir, url) {} }
            assertEquals(before, hosts())
        }
    }

    // Sends the bundle unless the request has its ETag.
    private fun answer(client: Socket, asked: MutableList<String?>) {
        val etag = client.getInputStream().bufferedReader().lineSequence().takeWhile { it.isNotEmpty() }
            .toList().firstOrNull { it.startsWith("If-None-Match: ") }?.substringAfter(": ")
        asked += etag
        val (status, body) = if (etag == "v1") "304 Not Modified" to ByteArray(0) else "200 OK" to bundle
        client.getOutputStream().apply {
            write("HTTP/1.1 $status\r\nETag: v1\r\nContent-Length: ${body.size}\r\nConnection: close\r\n\r\n".toByteArray())
            write(body)
            flush()
        }
    }
}

package io.github.tincr

import java.io.DataInputStream
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.net.HttpURLConnection
import java.net.URL
import java.util.zip.GZIPInputStream

// Keeps hosts/ equal to a gzipped tar of all host files of the network.
// Android refuses plain http.
object HostsBundle {
    private const val MAX_BYTES = 8 shl 20

    // What tinc allows as a node name. Rules out paths, too.
    internal val NAME = Regex("[A-Za-z0-9_]+")

    // Held by whoever writes to the network or replaces it.
    val lock = Any()

    // `apply` hands the new files to tincd. If it fails, the next pull does
    // all of this again.
    @Synchronized
    fun pull(dir: File, url: String, apply: () -> Unit) {
        val etag = File(dir, "bundle.etag")
        val conn = URL(url).openConnection() as? HttpURLConnection
            ?: throw IOException("not a web address")
        try {
            conn.connectTimeout = 15_000
            conn.readTimeout = 30_000
            if (etag.isFile) conn.setRequestProperty("If-None-Match", etag.readText())
            when (val code = conn.responseCode) {
                HttpURLConnection.HTTP_NOT_MODIFIED -> return
                HttpURLConnection.HTTP_OK -> {}
                else -> throw IOException("HTTP $code")
            }
            val bundle = conn.inputStream.use(::read)
            synchronized(lock) {
                if (NetworkConfig.load(dir).bundleUrl != url) throw IOException("this is another network now")
                sync(dir, bundle)
                apply()
                conn.getHeaderField("ETag")?.let(etag::writeText) ?: etag.delete()
            }
        } finally {
            conn.disconnect()
        }
    }

    // Host files by node name. All or nothing: a bundle with anything
    // else in it is not one.
    internal fun read(tgz: InputStream): Map<String, ByteArray> {
        val tar = DataInputStream(GZIPInputStream(tgz))
        val files = HashMap<String, ByteArray>()
        val header = ByteArray(512)
        var room = MAX_BYTES
        while (true) {
            tar.readFully(header)
            if (header.all { it == 0.toByte() }) {
                // At its end gzip compares the checksum.
                while (tar.read(header) != -1) Unit
                return files
            }
            val path = text(header, 0, 100)
            val name = path.removePrefix("./")
            val type = header[156].toInt().toChar()
            if (type == '5' && name.isEmpty()) continue
            val size = text(header, 124, 12).trim().toIntOrNull(8)
            if (type != '0' || !NAME.matches(name) || size == null) throw IOException("unexpected entry $path")
            if (size !in 0..room) throw IOException("too large")
            room -= size
            files[name] = ByteArray(size).also(tar::readFully)
            tar.readFully(header, 0, (512 - size % 512) % 512)
        }
    }

    // Touches only files that differ: tincd drops the connection to a node
    // whose file got newer. Each file is replaced at once, as tincd may
    // read it at any time.
    internal fun sync(dir: File, bundle: Map<String, ByteArray>) {
        val own = TincConf.name(dir) ?: throw IOException("no Name in tinc.conf")
        if (own !in bundle) throw IOException("$own is not in it")
        // It would leave us without a node to connect to.
        val relays = TincConf.connectTo(dir)
        if (relays.isNotEmpty() && relays.none(bundle::containsKey)) throw IOException("none of $relays is in it")
        val hosts = File(dir, "hosts")
        val tmp = File(dir, "hosts.new")
        for ((name, body) in bundle - own) {
            val file = File(hosts, name)
            if (file.isFile && file.readBytes().contentEquals(body)) continue
            tmp.writeBytes(body)
            if (!tmp.renameTo(file)) throw IOException("cannot replace $file")
        }
        for (file in hosts.listFiles().orEmpty()) {
            if (file.name !in bundle && !file.delete()) throw IOException("cannot delete $file")
        }
    }

    private fun text(header: ByteArray, at: Int, length: Int) =
        String(header, at, length, Charsets.ISO_8859_1).substringBefore('\u0000')
}

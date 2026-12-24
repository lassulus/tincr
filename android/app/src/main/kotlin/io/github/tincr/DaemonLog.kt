package io.github.tincr

import java.io.File
import java.io.IOException
import java.io.RandomAccessFile
import java.io.Writer
import java.time.LocalDateTime
import java.time.format.DateTimeFormatter

private val TIME = DateTimeFormatter.ofPattern("MM-dd HH:mm:ss")

// tincd's stderr with the local time, rotated to tincd.log.1 past maxBytes.
class DaemonLog(dir: File, private val maxBytes: Long = 512 * 1024) {
    val file = File(dir, "tincd.log")
    private val old = File(dir, "tincd.log.1")

    // Runs on tincd's stdout reader thread, where a throw kills the app.
    // The dir vanishes under a running daemon on re-join; drop the line.
    @Synchronized
    fun append(line: String) {
        if (file.length() >= maxBytes) {
            old.delete()
            file.renameTo(old)
        }
        try {
            file.appendText("${LocalDateTime.now().format(TIME)} $line\n")
        } catch (_: IOException) {
        }
    }

    fun copyTo(out: Writer) =
        listOf(old, file).filter { it.isFile }.forEach { log -> log.reader().use { it.copyTo(out) } }

    fun tail(maxLines: Int, maxBytes: Int = 32 * 1024): String {
        if (!file.isFile) return "(no log)"
        return file.tail(maxBytes).lines().takeLast(maxLines).joinToString("\n")
    }
}

// The last whole lines that fit into `maxBytes`.
fun File.tail(maxBytes: Int): String = RandomAccessFile(this, "r").use { f ->
    val start = (f.length() - maxBytes).coerceAtLeast(0)
    val buf = ByteArray((f.length() - start).toInt())
    f.seek(start)
    f.readFully(buf)
    val text = String(buf).trimEnd('\n')
    if (start > 0) text.substringAfter('\n') else text
}

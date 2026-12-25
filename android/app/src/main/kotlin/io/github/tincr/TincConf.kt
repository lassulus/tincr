package io.github.tincr

import java.io.File
import java.io.IOException

// What the app reads from tincd's own config files.
object TincConf {
    // Key and value. tinc keys end at whitespace or '='. Like tincd, skips
    // the byte order mark some editors start a file with.
    fun entry(line: String): Pair<String, String> {
        val text = line.removePrefix("\uFEFF").trim()
        val key = text.takeWhile { !it.isWhitespace() && it != '=' }
        return key.lowercase() to text.drop(key.length).trim().removePrefix("=").trim()
    }

    // HostsJob may delete a host file at any time.
    private fun lines(f: File): List<String> =
        try {
            f.readLines()
        } catch (_: IOException) {
            emptyList()
        }

    // The values of `k` and their lines.
    private fun all(f: File, k: String): List<IndexedValue<String>> =
        lines(f).withIndex()
            .map { (n, line) -> n to entry(line) }
            .filter { (_, e) -> e.first == k && e.second.isNotEmpty() }
            .map { (n, e) -> IndexedValue(n, e.second) }

    private fun first(f: File, k: String) = all(f, k).firstOrNull()

    fun subnets(hostFile: File): List<String> = all(hostFile, "subnet").map { it.value }

    fun name(dir: File): String? = first(File(dir, "tinc.conf"), "name")?.value

    fun onDemand(dir: File): Boolean = first(File(dir, "tinc.conf"), "ondemand")?.value.equals("yes", ignoreCase = true)

    fun connectTo(dir: File): List<String> = all(File(dir, "tinc.conf"), "connectto").map { it.value }

    // tincd merges both files, sorts by line and then by path, and takes
    // the first.
    fun port(dir: File): String? =
        listOfNotNull(name(dir)?.let { "hosts/$it" }, "tinc.conf")
            .mapNotNull { first(File(dir, it), "port") }
            .minByOrNull { it.index }?.value

    // An app may not bind below 1024, and tinc's default is 655. With
    // port 0 the kernel picks, and peers learn the port from the handshake.
    fun options(dir: File): List<String> {
        val port = port(dir)?.toIntOrNull()
        return if (port == null || port in 1..1023) listOf("Port=0") else emptyList()
    }
}

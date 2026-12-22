package io.github.tincr

import java.io.File

// What the app reads from tincd's own config files.
object TincConf {
    // Key and value. tinc keys end at whitespace or '='.
    fun entry(line: String): Pair<String, String> {
        val key = line.trim().takeWhile { !it.isWhitespace() && it != '=' }
        return key.lowercase() to line.trim().drop(key.length).trim().removePrefix("=").trim()
    }

    // The first value of `k` and its line.
    private fun first(f: File, k: String): IndexedValue<String>? =
        f.takeIf { it.isFile }?.readLines().orEmpty().withIndex()
            .map { (n, line) -> n to entry(line) }
            .firstOrNull { (_, e) -> e.first == k && e.second.isNotEmpty() }
            ?.let { (n, e) -> IndexedValue(n, e.second) }

    fun name(dir: File): String? = first(File(dir, "tinc.conf"), "name")?.value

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

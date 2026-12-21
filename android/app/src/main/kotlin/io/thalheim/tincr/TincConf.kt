package io.thalheim.tincr

import java.io.File

// What the app reads from tincd's own config files.
object TincConf {
    // tinc keys end at whitespace or '='.
    private fun key(line: String) =
        line.trim().takeWhile { !it.isWhitespace() && it != '=' }.lowercase()

    // The first value of `k` and its line.
    private fun first(f: File, k: String): IndexedValue<String>? =
        f.takeIf { it.isFile }?.readLines().orEmpty().withIndex()
            .filter { key(it.value) == k }
            .map { (n, line) -> IndexedValue(n, line.trim().drop(k.length).trim().removePrefix("=").trim()) }
            .firstOrNull { it.value.isNotEmpty() }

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

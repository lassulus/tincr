package io.github.tincr

import android.net.LocalSocket
import android.net.LocalSocketAddress
import java.io.BufferedReader
import java.io.File
import java.io.InputStreamReader

// Control-socket client: greeting `0 ^COOKIE 0` (two reply
// lines), then `18 <req> [arg]` acked with `18 <req> <result>`.
class TincCtl(private val dir: File) {
    companion object {
        const val REQ_STOP = 0
        const val REQ_RELOAD = 1
        const val REQ_DUMP_NODES = 3
        const val REQ_DUMP_SUBNETS = 5
        const val REQ_RETRY = 10
        const val REQ_DNS_FORWARD = 17
        const val REQ_KEEPALIVE = 18

        // A stuck tincd must not hold the caller's thread for good.
        private const val TIMEOUT_MS = 5_000
    }

    private fun cookie(): String? =
        File(dir, "tincd.pid").takeIf { it.isFile }
            ?.readText()?.split(Regex("\\s+"))?.getOrNull(1)

    fun request(req: Int, vararg args: String): Boolean = result(req, *args) == 0

    // The number in the ack, null if tincd did not answer.
    fun result(req: Int, vararg args: String): Int? =
        converse(req, *args)?.lastOrNull()?.split(' ')?.getOrNull(2)?.toIntOrNull()

    // Node name -> reachable, from `dump nodes` (status bit 4).
    fun nodes(): Map<String, Boolean> = converse(REQ_DUMP_NODES).orEmpty()
        .mapNotNull { it.split(' ') }
        .filter { it.size > 12 }
        .associate { it[2] to ((it[12].toIntOrNull(16) ?: 0) and 0x10 != 0) }

    // Node name -> the subnets it announces, from `dump subnets`.
    fun subnets(): Map<String, List<String>> = converse(REQ_DUMP_SUBNETS).orEmpty()
        .map { it.split(' ') }
        .filter { it.size > 3 }
        .groupBy({ it[3] }, { it[2] })

    // Lines up to and including the `18 <req> ...` terminator.
    private fun converse(req: Int, vararg args: String): List<String>? {
        val cookie = cookie() ?: return null
        return try {
            LocalSocket().use { sock ->
                sock.connect(
                    LocalSocketAddress(
                        File(dir, "tincd.socket").absolutePath,
                        LocalSocketAddress.Namespace.FILESYSTEM,
                    )
                )
                sock.soTimeout = TIMEOUT_MS
                val r = BufferedReader(InputStreamReader(sock.inputStream))
                sock.outputStream.write("0 ^$cookie 0\n".toByteArray())
                r.readLine() ?: return null
                r.readLine() ?: return null
                val line = (listOf("18", "$req") + args.filter { it.isNotEmpty() }).joinToString(" ", postfix = "\n")
                sock.outputStream.write(line.toByteArray())
                val out = mutableListOf<String>()
                while (true) {
                    val line = r.readLine() ?: return null
                    out.add(line)
                    if (line.split(' ').size <= 3) break
                }
                out
            }
        } catch (e: java.io.IOException) {
            null
        }
    }
}

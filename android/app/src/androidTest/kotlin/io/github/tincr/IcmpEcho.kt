package io.github.tincr

import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import java.io.Closeable
import java.io.FileDescriptor
import kotlin.concurrent.thread

// Stands in for the gate's tun: one end of a socketpair goes to tincd
// (Device = @NAME), this end answers the ICMP echo requests it writes.
class IcmpEcho(name: String) : Closeable {
    private val ours = FileDescriptor()
    private val theirs = FileDescriptor()
    private val server: TunFdServer

    init {
        Os.socketpair(OsConstants.AF_UNIX, OsConstants.SOCK_SEQPACKET, 0, ours, theirs)
        server = TunFdServer(name, theirs)
    }

    fun handOver(alive: () -> Boolean): Boolean {
        val ok = server.serveOnce(10_000, alive)
        Os.close(theirs)
        if (ok) thread(name = "icmp-echo", isDaemon = true) { loop() }
        return ok
    }

    private fun loop() {
        val buf = ByteArray(2048)
        while (true) {
            val n = try {
                Os.read(ours, buf, 0, buf.size)
            } catch (_: ErrnoException) {
                return
            }
            if (n <= 0) return
            if (reply(buf, n)) Os.write(ours, buf, 0, n)
        }
    }

    // ICMPv6 echo request -> echo reply in place.
    private fun reply(p: ByteArray, n: Int): Boolean {
        if (n < 48 || p[0].toInt() shr 4 != 6 || p[6].toInt() != 58 || p[40] != 128.toByte()) return false
        val src = p.copyOfRange(8, 24)
        p.copyInto(p, 8, 24, 40)
        src.copyInto(p, 24)
        p[40] = 129.toByte()
        // The type grew by 0x100, so the checksum shrinks by it (RFC 1624).
        var sum = ((p[42].toInt() and 0xff) shl 8 or (p[43].toInt() and 0xff)) + 0xfeff
        sum = (sum and 0xffff) + (sum shr 16)
        p[42] = (sum shr 8).toByte()
        p[43] = sum.toByte()
        return true
    }

    override fun close() {
        server.close()
        try {
            Os.shutdown(ours, OsConstants.SHUT_RDWR)
            Os.close(ours)
        } catch (_: ErrnoException) {
        }
    }
}

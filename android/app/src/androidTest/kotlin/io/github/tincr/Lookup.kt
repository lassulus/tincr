package io.github.tincr

import java.net.InetAddress

// Run by the shell user: the app itself is outside of its VPN.
object Lookup {
    @JvmStatic
    fun main(args: Array<String>) = println(InetAddress.getByName(args[0]).hostAddress)
}

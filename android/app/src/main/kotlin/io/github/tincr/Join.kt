package io.github.tincr

import io.github.tincr.ui.JoinError
import java.io.File
import java.net.InetAddress

// Reads invitation links, and derives vpn.conf from the invitation.
object Join {
    private val LINK = Regex("""(\[[^\s\]]+]|[^\s/:\[\]<>()"']+)(:\d+)?/[0-9A-Za-z_-]{48}(?![0-9A-Za-z_-])""")
    private const val LABEL = "[0-9A-Za-z_-]{1,63}"
    private val DOMAIN = Regex("""$LABEL(\.$LABEL)*""")
    internal const val DEVICE = "DeviceType = fd\nDevice = @tincr-tun\n"

    // `HOST[:PORT]/SLUG` out of a link or a whole message.
    fun parseLink(s: String): String? = LINK.find(s)?.value

    // May run again after an interruption.
    internal fun finish(dir: File) {
        File(dir, "vpn.conf").writeText(vpnConf(File(dir, "invitation-data").readLines()))
        val conf = File(dir, "tinc.conf")
        if (DEVICE !in conf.readText()) conf.appendText(DEVICE)
        File(dir, "tinc-up").delete()
        // A second copy of the key, if tinc was killed right at the end.
        File(dir, "ed25519_key.priv.pending").delete()
    }

    // First chunk (up to the next `Name =`) is our config, later chunks
    // are peers' host files whose Address must not sit inside a route.
    internal fun vpnConf(data: List<String>): String {
        val entries = data.map(TincConf::entry)
        val own = entries.firstOrNull { it.first == "name" }?.second
        var network: String? = null
        var inviter: String? = null
        var bundle: String? = null
        val addrs = mutableListOf<CidrAddr>()
        val routes = mutableListOf<CidrAddr>()
        val dns = mutableListOf<InetAddress>()
        var suffix = ""
        val peerAddrs = mutableListOf<String>()
        var chunk = 0
        for ((k, v) in entries) {
            if (k == "name" && v != own) chunk++
            when {
                chunk == 0 && k == "netname" -> network = v
                chunk == 0 && k == "connectto" && inviter == null -> inviter = v
                chunk == 0 && k == "bundleurl" -> bundle = v
                chunk == 0 && k == "ifconfig" ->
                    cidr(v)?.takeUnless { ipLiteral(it.address)!!.isAnyLocalAddress }?.let(addrs::add)
                chunk == 0 && k == "route" -> cidr(v.substringBefore(' '))?.let { routes.add(subnet(it)) }
                chunk == 0 && k == "dnsaddress" -> ipLiteral(v)?.let(dns::add)
                chunk == 0 && k == "dnssuffix" -> suffix = v.trim('.')
                chunk > 0 && k == "address" -> peerAddrs.add(v.substringBefore(' '))
            }
        }
        if (addrs.isEmpty()) {
            throw JoinError(
                R.string.join_no_address,
                "The invitation has no usable Ifconfig line, see tinc(8). To invite this device again:\ntinc invite --replace $own",
            )
        }
        for (a in peerAddrs) {
            val ip = ipLiteral(a) ?: continue
            val hit = (routes + addrs.map { subnet(it) }).firstOrNull { subnet(CidrAddr(ip.hostAddress!!, it.prefix)) == it }
            if (hit != null) {
                throw JoinError(R.string.join_unusable, "Peer address $a lies inside routed ${hit.address}/${hit.prefix}.")
            }
        }
        return buildString {
            network?.let { append("network $it\n") }
            inviter?.let { append("inviter $it\n") }
            bundle?.let { append("bundle $it\n") }
            addrs.forEach { append("address ${it.address}/${it.prefix}\n") }
            routes.forEach { append("route ${it.address}/${it.prefix}\n") }
            dnsServers(dns, addrs.map { ipLiteral(it.address)!! }).forEach { append("dns ${it.hostAddress}\n") }
            if (DOMAIN.matches(suffix)) append("domain $suffix\n")
        }
    }

    // Android sends every lookup there, so a bad one breaks websites too.
    // tincd answers on one per family.
    private fun dnsServers(dns: List<InetAddress>, own: List<InetAddress>) = dns
        .filterNot { it.isAnyLocalAddress || it.isLoopbackAddress || it.isLinkLocalAddress || it.isMulticastAddress }
        .filter { server -> server !in own && own.any { it.javaClass == server.javaClass } }
        .distinctBy { it.javaClass }

    // Null for what VpnService.Builder would refuse at every start.
    internal fun cidr(s: String): CidrAddr? {
        val address = s.substringBefore('/')
        val prefix = s.substringAfter('/', "").toIntOrNull() ?: return null
        val ip = ipLiteral(address) ?: return null
        if (ip.isLoopbackAddress || prefix !in 0..ip.address.size * 8) return null
        return CidrAddr(address, prefix)
    }

    internal fun subnet(c: CidrAddr): CidrAddr {
        val b = InetAddress.getByName(c.address).address
        for (i in b.indices) {
            val keep = (c.prefix - i * 8).coerceIn(0, 8)
            b[i] = (b[i].toInt() and (0xFF shl (8 - keep) and 0xFF)).toByte()
        }
        return CidrAddr(InetAddress.getByAddress(b).hostAddress!!, c.prefix)
    }
}

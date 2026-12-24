package io.github.tincr

import java.net.Inet6Address
import java.net.InetAddress

// The networks below the VPN and the one tincd's sockets use. The
// default network cannot be asked: for an Always-on VPN app Android
// reports the VPN itself, although the app is excluded from it.
// `ownDns` are the VPN's DNS servers, which are tincd.
class Underlay(ownDns: List<String>) {
    data class Link(
        val wifi: Boolean,
        val cellular: Boolean,
        val ethernet: Boolean,
        // A captive portal let us through.
        val validated: Boolean,
        val operator: String?,
    )

    data class Pick(val network: VpnCore.Network, val dns: List<String>)

    private val own = ownDns.mapNotNull { runCatching { InetAddress.getByName(it) }.getOrNull() }
    private val links = HashMap<Long, Link>()
    private val resolvers = HashMap<Long, List<String>>()
    private val routers = HashMap<Long, List<String>>()

    fun link(handle: Long, link: Link) {
        links[handle] = link
    }

    // As tincd takes them. A link-local one needs the interface.
    fun resolvers(handle: Long, servers: List<InetAddress>, ifindex: Int) {
        resolvers[handle] = servers.filterNot { it in own }.map {
            val address = it.hostAddress!!
            if (it is Inet6Address && it.isLinkLocalAddress) "[${address.substringBefore('%')}%$ifindex]:53" else address
        }
    }

    // One IPv4 and one IPv6 router, in that order. A new id moves the
    // doorbell, so a router that goes still counts until the network is
    // lost. IPv6 routers answer in any order: the lowest one counts.
    fun routers(handle: Long, gateways: List<InetAddress>) {
        val old = routers[handle].orEmpty()
        val (v6, v4) = gateways.mapNotNull { it.hostAddress?.substringBefore('%') }.partition { ':' in it }
        val oldV4 = old.firstOrNull { ':' !in it }
        val newV4 = v4.minOrNull() ?: oldV4
        // Another IPv4 router: we roamed, and the old IPv6 one is gone too.
        val oldV6 = if (oldV4 == null || newV4 == oldV4) old.filter { ':' in it } else emptyList()
        routers[handle] = listOfNotNull(newV4, (v6 + oldV6).minOrNull())
    }

    fun lost(handle: Long) {
        links.remove(handle)
        resolvers.remove(handle)
        routers.remove(handle)
    }

    // The network Android makes the default: a validated one first,
    // then Ethernet over Wi-Fi over cellular.
    fun pick(): Pick? {
        val (handle, link) = links.filterKeys { it in resolvers }
            .maxByOrNull { (_, link) -> rank(link) } ?: return null
        val id = Doorbell.networkId(link.wifi, link.cellular, link.operator, routers[handle].orEmpty())
        return Pick(VpnCore.Network(handle, id, link.validated), resolvers.getValue(handle))
    }

    private fun rank(link: Link): Int {
        val transport = when {
            link.ethernet -> 3
            link.wifi -> 2
            link.cellular -> 0
            else -> 1
        }
        return (if (link.validated) 10 else 0) + transport
    }
}

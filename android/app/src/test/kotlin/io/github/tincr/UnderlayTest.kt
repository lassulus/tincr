package io.github.tincr

import io.github.tincr.Underlay.Link
import java.net.InetAddress
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class UnderlayTest {
    private val wifi = Link(wifi = true, cellular = false, ethernet = false, validated = true, operator = null)
    private val cell = Link(wifi = false, cellular = true, ethernet = false, validated = true, operator = "26201")

    private fun addrs(vararg s: String) = s.map { InetAddress.getByName(it) }

    private fun Underlay.add(handle: Long, link: Link, vararg dns: String) {
        link(handle, link)
        resolvers(handle, addrs(*dns), 7)
    }

    @Test
    fun wifiWinsOnceItIsValidated() {
        val u = Underlay(emptyList())
        u.add(1, cell, "10.0.0.1")
        u.add(2, wifi.copy(validated = false), "192.168.1.1")
        assertEquals("cell:26201", u.pick()!!.network.id)
        u.link(2, wifi)
        u.routers(2, addrs("192.168.1.1"))
        val pick = u.pick()!!
        assertEquals(VpnCore.Network(2, "wifi:192.168.1.1", validated = true), pick.network)
        assertEquals(listOf("192.168.1.1"), pick.dns)
    }

    // Many homes have a router at the same IPv4 address.
    @Test
    fun wifiIsKnownByBothAddressesOfItsRouter() {
        val u = Underlay(emptyList())
        u.add(1, wifi, "192.168.1.1")
        u.routers(1, addrs("fe80::2", "192.168.1.1", "fe80::1"))
        val id = "wifi:192.168.1.1+fe80:0:0:0:0:0:0:1"
        assertEquals(id, u.pick()!!.network.id)
        // Leaving a Wi-Fi, its IPv6 route goes first.
        u.routers(1, addrs("192.168.1.1"))
        assertEquals(id, u.pick()!!.network.id)
    }

    @Test
    fun wifiIdDoesNotDependOnWhichRouterAnswersFirst() {
        val u = Underlay(emptyList())
        u.add(1, wifi, "192.168.1.1")
        u.routers(1, addrs("192.168.1.1", "fe80::2"))
        u.routers(1, addrs("192.168.1.1", "fe80::2", "fe80::1"))
        assertEquals("wifi:192.168.1.1+fe80:0:0:0:0:0:0:1", u.pick()!!.network.id)
    }

    // Access points of one Wi-Fi may be on different networks.
    @Test
    fun roamingToAnotherIpv4RouterChangesTheId() {
        val u = Underlay(emptyList())
        u.add(1, wifi, "192.168.1.1")
        u.routers(1, addrs("192.168.1.1", "fe80::1"))
        u.routers(1, addrs("192.168.2.1", "fe80::2"))
        assertEquals("wifi:192.168.2.1+fe80:0:0:0:0:0:0:2", u.pick()!!.network.id)
    }

    @Test
    fun lostNetworkFallsBackToTheNextOne() {
        val u = Underlay(emptyList())
        u.add(1, cell, "10.0.0.1")
        u.add(2, wifi, "192.168.1.1")
        u.lost(2)
        assertEquals(1L, u.pick()!!.network.handle)
        u.lost(1)
        assertNull(u.pick())
    }

    @Test
    fun networkWithoutLinkPropertiesIsNotPicked() {
        val u = Underlay(emptyList())
        u.link(1, wifi)
        assertNull(u.pick())
    }

    @Test
    fun resolversAsTincdTakesThem() {
        val u = Underlay(listOf("10.243.0.53"))
        u.add(1, wifi, "fe80::1", "10.243.0.53", "2001:db8::53", "192.168.1.1")
        assertEquals(listOf("[fe80:0:0:0:0:0:0:1%7]:53", "2001:db8:0:0:0:0:0:53", "192.168.1.1"), u.pick()!!.dns)
    }
}

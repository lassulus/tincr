package io.github.tincr

import io.github.tincr.ui.JoinError
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Test

class JoinTest {
    private val slug = "A".repeat(48)

    @Test
    fun parsesLinks() {
        assertEquals("h:1/$slug", Join.parseLink("tinc://join/h:1/$slug"))
        assertEquals("h/$slug", Join.parseLink(" h/$slug\n"))
        assertEquals("[::1]:655/$slug", Join.parseLink("tinc:[::1]:655/$slug"))
        assertEquals("vpn.example.org/$slug", Join.parseLink("Hi! Join us:\ntinc://join/vpn.example.org/$slug. See you"))
        assertEquals("müller.example:1/$slug", Join.parseLink("(müller.example:1/$slug)"))
        assertNull(Join.parseLink("h/short"))
        assertNull(Join.parseLink("h/${slug}A"))
        assertNull(Join.parseLink("https://example.com/"))
    }

    @Test
    fun vpnConfFromInvitation() {
        val data = """
            Name = phone
            NetName = mesh
            ConnectTo = gate
            Ifconfig 10.243.42.42/16
            Route = 10.243.0.0/16
            Route = 42::/16
            BundleUrl = https://example.org/hosts.tar.gz
            #-------------------------------------#
            Name = gate
            Address = 192.0.2.1 655
            Subnet = 10.243.0.1
        """.trimIndent().lines()
        assertEquals(
            "network mesh\ninviter gate\nbundle https://example.org/hosts.tar.gz\naddress 10.243.42.42/16\nroute 10.243.0.0/16\nroute 42:0:0:0:0:0:0:0/16\n",
            Join.vpnConf(data),
        )
    }

    @Test
    fun peerAddressInsideRouteIsRefused() {
        val data = """
            Name = phone
            Ifconfig = 10.243.42.42/16
            Name = gate
            Address = 10.243.0.1
        """.trimIndent().lines()
        val e = assertThrows(JoinError::class.java) { Join.vpnConf(data) }
        assertEquals("Peer address 10.243.0.1 lies inside routed 10.243.0.0/16.", e.details)
    }

    @Test
    fun nothingThatAndroidRefusesGetsIntoVpnConf() {
        val data = """
            Name = phone
            Ifconfig = 10.5.0.2/33
            Ifconfig = 0.0.0.0/24
            Ifconfig = gate.example/24
            Ifconfig = 10.5.0.2/24
            Route = 10.6.5.5/16
            Route = 127.0.0.1/8
            Route = 10.7.0.0/-1
            Route = 10.8.0.999/24
        """.trimIndent().lines()
        assertEquals("address 10.5.0.2/24\nroute 10.6.0.0/16\n", Join.vpnConf(data))
    }

    @Test
    fun missingIfconfigIsRefused() {
        val e = assertThrows(JoinError::class.java) { Join.vpnConf(listOf("Name = phone")) }
        assertEquals(JoinError.NO_ADDRESS, e.text)
    }
}

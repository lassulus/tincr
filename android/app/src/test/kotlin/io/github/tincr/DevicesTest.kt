package io.github.tincr

import io.github.tincr.ui.Device
import java.io.File
import org.junit.Assert.assertEquals
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

class DevicesTest {
    @get:Rule
    val folder = TemporaryFolder()

    private fun network(): NetworkConfig {
        val hosts = File(folder.root, "hosts").apply { mkdirs() }
        File(folder.root, "tinc.conf").writeText("Name = phone\n")
        File(folder.root, "vpn.conf").writeText("address 10.0.0.2/24\n")
        File(hosts, "phone").writeText("Ed25519PublicKey = x\n")
        File(hosts, "gate").writeText("Subnet = 10.9.0.0/16\nSubnet = 10.0.0.1/32#5\n")
        File(hosts, "Attic").writeText("Address = 192.0.2.1\n")
        return NetworkConfig.load(folder.root)
    }

    @Test
    fun knowsEveryoneThatTincdOrAHostFileKnows() {
        val nodes = mapOf("phone" to true, "laptop" to true, "gate" to false)
        val subnets = mapOf("laptop" to listOf("fe:fd:0:0:0:1", "fd00::3", "10.0.0.3#10", "10.8.0.0/16"))
        assertEquals(
            listOf(
                Device("laptop", "10.0.0.3", online = true),
                Device("phone", "10.0.0.2", online = true, self = true),
                Device("Attic", null, online = false),
                Device("gate", "10.0.0.1", online = false),
            ),
            devices(network(), nodes, subnets),
        )
    }

    // Asleep or off, tincd says nothing about who is online.
    @Test
    fun withoutAnAnswerNobodyIsCalledOffline() {
        assertEquals(listOf(null, null, null), devices(network(), emptyMap(), emptyMap()).map { it.online })
    }
}

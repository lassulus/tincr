package io.github.tincr

import io.github.tincr.ui.Device
import java.io.File
import java.net.Inet4Address
import java.net.InetAddress

// Everyone tincd reports or who has a host file, online ones first. `nodes`
// and `subnets` are what tincd says about each name, empty if it was not asked.
fun devices(config: NetworkConfig, nodes: Map<String, Boolean>, subnets: Map<String, List<String>>): List<Device> =
    (nodes.keys + config.hosts).map { name ->
        val self = name == config.name
        val known = subnets(config, name, subnets) + if (self) config.addresses.map { it.address } else emptyList()
        Device(name, address(known), online = if (nodes.isEmpty()) null else nodes[name] == true, self = self)
    }.sortedWith(compareBy({ it.online != true }, { it.name.lowercase() }))

// The device that has each address.
fun owners(config: NetworkConfig, subnets: Map<String, List<String>>): Map<InetAddress, String> =
    (subnets.keys + config.hosts).flatMap { name ->
        subnets(config, name, subnets).mapNotNull { s -> ipLiteral(host(s))?.let { it to name } }
    }.toMap()

private fun subnets(config: NetworkConfig, name: String, subnets: Map<String, List<String>>) =
    subnets[name].orEmpty() + TincConf.subnets(File(config.dir, "hosts/$name"))

private fun host(subnet: String) = subnet.substringBefore('#').removeSuffix("/32").removeSuffix("/128")

// One device's own address, IPv4 first as it is easier to type.
private fun address(subnets: List<String>): String? =
    subnets.map(::host)
        .mapNotNull { s -> ipLiteral(s)?.let { s to it } }
        .minByOrNull { (_, ip) -> ip !is Inet4Address }?.first

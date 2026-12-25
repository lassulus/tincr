package io.github.tincr

import android.content.Context
import java.io.File
import java.net.InetAddress

private const val OCTET = """(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)"""
private val LITERAL = Regex("""$OCTET(\.$OCTET){3}|[0-9A-Fa-f:.]*:[0-9A-Fa-f:.]*""")

// Null for anything else, names are never looked up.
fun ipLiteral(s: String): InetAddress? =
    if (LITERAL.matches(s)) runCatching { InetAddress.getByName(s) }.getOrNull() else null

val Context.networkDir: File
    get() = File(filesDir, "networks/default")

data class CidrAddr(val address: String, val prefix: Int)

// App-side settings from vpn.conf next to the tinc config tree.
data class NetworkConfig(
    val dir: File,
    val network: String?,
    val inviter: String?,
    val addresses: List<CidrAddr>,
    val routes: List<CidrAddr>,
    val dnsServers: List<String>,
    // Domain of the hostnames. Those in `searchDomains` also resolve
    // without the domain.
    val dnsSuffix: String?,
    val searchDomains: List<String>,
    val mtu: Int,
    // See HostsBundle.
    val bundleUrl: String? = null,
) {
    val name: String? by lazy { TincConf.name(dir) }
    val dnsOptions: List<String>
        get() = dnsServers.map { "DNSAddress=$it" } + listOfNotNull(dnsSuffix?.let { "DNSSuffix=$it" })

    fun withoutDns() = copy(dnsServers = emptyList(), dnsSuffix = null, searchDomains = emptyList())

    val hosts: List<String>
        get() = File(dir, "hosts").list()?.sorted().orEmpty()

    companion object {
        fun load(dir: File): NetworkConfig {
            val addresses = mutableListOf<CidrAddr>()
            val routes = mutableListOf<CidrAddr>()
            val dns = mutableListOf<String>()
            val domains = mutableListOf<String>()
            var suffix: String? = null
            var mtu = 1400
            var network: String? = null
            var inviter: String? = null
            var bundleUrl: String? = null

            val f = File(dir, "vpn.conf")
            if (f.isFile) {
                f.forEachLine { line ->
                    val t = line.trim()
                    if (t.isEmpty() || t.startsWith("#")) return@forEachLine
                    val (key, value) = t.split(Regex("\\s+"), limit = 2)
                        .takeIf { it.size == 2 } ?: return@forEachLine
                    when (key.lowercase()) {
                        "network" -> network = value
                        "inviter" -> inviter = value
                        "bundle" -> bundleUrl = value
                        "address" -> cidr(value)?.let { addresses.add(it) }
                        "route" -> cidr(value)?.let { routes.add(it) }
                        "dns" -> dns.add(value)
                        "suffix" -> suffix = value
                        "domain" -> domains.add(value)
                        "mtu" -> value.toIntOrNull()?.let { mtu = it }
                    }
                }
            }
            val config = NetworkConfig(dir, network, inviter, addresses, routes, dns, suffix ?: domains.firstOrNull(), domains, mtu, bundleUrl)
            // tincd does not start with only one of the two.
            return if (dns.isEmpty() || config.dnsSuffix == null) config.withoutDns() else config
        }

        private fun cidr(s: String): CidrAddr? {
            val parts = s.split("/")
            if (parts.size != 2) return null
            val prefix = parts[1].toIntOrNull() ?: return null
            return CidrAddr(parts[0], prefix)
        }
    }
}

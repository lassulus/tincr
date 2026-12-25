package io.github.tincr

import io.github.tincr.ui.JoinError
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.util.zip.ZipInputStream

// A network as a zip of its config directory, for a device that keeps its
// key. The directory may be a folder in the zip.
object ConfigZip {
    // Anything else, such as scripts, stays out.
    private val FILE = Regex("(.*/)?(tinc\\.conf|vpn\\.conf|ed25519_key\\.priv|hosts/[A-Za-z0-9_]+)")

    // The app sets these itself. A proxy can be a shell command.
    private val DROPPED = setOf(
        "devicetype", "device", "ed25519privatekeyfile", "ed25519publickeyfile", "privatekeyfile", "publickeyfile",
        "dnsaddress", "dnssuffix", "dnsforward", "proxy",
    )

    private const val MAX_BYTES = 8 shl 20

    fun unpack(input: InputStream, dir: File) {
        val files = read(input)
        val root = files.keys.map { it.first }.filter { it to "tinc.conf" in files }.minByOrNull { it.length }
            ?: refuse("The zip has no tinc.conf.")
        File(dir, "hosts").mkdirs()
        for ((path, body) in files) if (path.first == root) File(dir, path.second).writeBytes(body)

        // tincd would expand a `$HOST`.
        if (TincConf.name(dir)?.matches(HostsBundle.NAME) != true) refuse("tinc.conf has no usable Name.")
        if (!File(dir, "ed25519_key.priv").isFile) refuse("The zip has no ed25519_key.priv.")
        val config = NetworkConfig.load(dir)
        if (config.addresses.isEmpty()) refuse("vpn.conf has no address.")
        unusable(config)?.let { refuse("vpn.conf has an unusable $it.") }

        // tincd reads its settings from the phone's own host file, too.
        val conf = File(dir, "tinc.conf")
        for (file in listOf(conf) + File(dir, "hosts").listFiles().orEmpty()) {
            val lines = file.readLines()
            val rest = lines.filter { TincConf.entry(it).first !in DROPPED }
            if (file == conf || rest != lines) file.writeText(rest.joinToString("") { "$it\n" })
        }
        conf.appendText(Join.DEVICE)
    }

    // What VpnService.Builder would refuse at every start.
    private fun unusable(config: NetworkConfig): String? {
        fun bad(c: CidrAddr) = Join.cidr("${c.address}/${c.prefix}") == null
        fun badHost(c: CidrAddr) = bad(c) || ipLiteral(c.address)!!.isAnyLocalAddress
        config.addresses.firstOrNull(::badHost)
            ?.let { return "address ${it.address}/${it.prefix}" }
        config.routes.firstOrNull { bad(it) || ipLiteral(Join.subnet(it).address) != ipLiteral(it.address) }
            ?.let { return "route ${it.address}/${it.prefix}" }
        // TincrVpnService routes them like this.
        config.dnsServers.firstOrNull { badHost(CidrAddr(it, if (':' in it) 128 else 32)) }
            ?.let { return "dns $it" }
        // tincd answers on one per family.
        (config.dnsServers - config.dnsServers.distinctBy { ':' in it }).firstOrNull()
            ?.let { return "second dns $it" }
        // IPv6 needs 1280.
        return if (config.mtu in 1280..65535) null else "mtu ${config.mtu}"
    }

    // By folder and name. The charset takes any bytes as a name.
    private fun read(input: InputStream): Map<Pair<String, String>, ByteArray> {
        val zip = ZipInputStream(input, Charsets.ISO_8859_1)
        val files = HashMap<Pair<String, String>, ByteArray>()
        val buffer = ByteArray(8192)
        var room = MAX_BYTES
        while (true) {
            val entry = try {
                zip.nextEntry ?: return files
            } catch (e: IllegalArgumentException) {
                // Before Android 15, for a name that claims to be UTF-8.
                throw IOException(e)
            }
            val (folder, name) = FILE.matchEntire(entry.name)?.destructured ?: continue
            val body = ByteArrayOutputStream()
            while (true) {
                val n = zip.read(buffer)
                if (n == -1) break
                room -= n
                if (room < 0) refuse("The zip is too large.")
                body.write(buffer, 0, n)
            }
            files[folder to name] = body.toByteArray()
        }
    }

    private fun refuse(details: String): Nothing = throw JoinError(R.string.import_failed, details)
}

package io.github.tincr

import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.NetworkCapabilities
import android.net.VpnService
import android.os.Process
import io.github.tincr.VpnCore.Phase
import io.github.tincr.ui.JoinStep
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import java.io.File
import java.net.Inet6Address
import java.net.NetworkInterface
import java.util.concurrent.CopyOnWriteArraySet
import kotlin.concurrent.thread
import kotlinx.coroutines.runBlocking
import org.junit.After
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith

// Two-node mesh inside the emulator: the app's own libtincd.so
// also runs the peer ("gate", dummy device) on 127.0.0.1.
@RunWith(AndroidJUnit4::class)
class MeshTest {
    private val ctx: Context =
        InstrumentationRegistry.getInstrumentation().targetContext
    private var gate: Tincd? = null
    private var echo: IcmpEcho? = null
    private val seen = CopyOnWriteArraySet<Phase>()

    private fun copyAssets(from: String, to: File) {
        val assets = InstrumentationRegistry.getInstrumentation().context.assets
        for (name in assets.list(from).orEmpty()) {
            val src = "$from/$name"
            if (assets.list(src).orEmpty().isNotEmpty()) {
                copyAssets(src, File(to, name))
            } else {
                File(to, name).apply { parentFile!!.mkdirs() }
                    .outputStream().use { assets.open(src).copyTo(it) }
            }
        }
    }

    private fun shell(cmd: String): String {
        val pfd = InstrumentationRegistry.getInstrumentation().uiAutomation
            .executeShellCommand(cmd)
        return android.os.ParcelFileDescriptor.AutoCloseInputStream(pfd)
            .use { String(it.readBytes()) }
    }

    private fun poll(timeoutMs: Long, what: String, cond: () -> Boolean) {
        val deadline = System.currentTimeMillis() + timeoutMs
        while (System.currentTimeMillis() < deadline) {
            if (cond()) return
            Thread.sleep(500)
        }
        val logs = listOf("networks/default/tincd.log", "gate/tincd.log")
            .joinToString("\n") { rel ->
                val f = File(ctx.filesDir, rel)
                "== $rel ==\n" + if (f.isFile) {
                    f.readLines().takeLast(15).joinToString("\n")
                } else {
                    "(missing)"
                }
            }
        val logcat = shell("logcat -d -s tincr tincr:I AndroidRuntime:E")
            .lines().takeLast(20).joinToString("\n")
        val appops = shell("appops get ${ctx.packageName} ACTIVATE_VPN")
        val prepared = VpnService.prepare(ctx) == null
        throw AssertionError(
            "timeout: $what\n$logs\n== logcat ==\n$logcat\n" +
                "appops: $appops prepared: $prepared status: ${status()} seen: $seen " +
                "tincd: ${Tincd.pids()} tun: ${tunUp()} DNSForward: ${forwardList()}"
        )
    }

    private val phoneDir = File(ctx.filesDir, "networks/default")
    private val gateDir = File(ctx.filesDir, "gate")

    private fun freshDirs(withPhone: Boolean) {
        phoneDir.deleteRecursively()
        gateDir.deleteRecursively()
        if (withPhone) copyAssets("mesh/phone", phoneDir)
        copyAssets("mesh/gate", gateDir)
    }

    private fun tinc(dir: File, vararg args: String): String {
        val bin = File(ctx.applicationInfo.nativeLibraryDir, "libtincd.so")
        val p = ProcessBuilder(
            bin.absolutePath, "ctl", "--batch", "-c", dir.absolutePath,
            "--pidfile", File(dir, "tincd.pid").absolutePath, *args,
        ).redirectErrorStream(true).start()
        val out = p.inputStream.bufferedReader().readText()
        check(p.waitFor() == 0) { "tinc ${args.joinToString(" ")}: $out" }
        return out
    }

    private fun status() = TincrVpnService.status.value

    private fun start() {
        ctx.startForegroundService(Intent(ctx, TincrVpnService::class.java))
    }

    private fun stop() {
        ctx.startService(Intent(ctx, TincrVpnService::class.java).setAction(TincrVpnService.ACTION_STOP))
    }

    private fun allowVpn() {
        shell("appops set ${ctx.packageName} ACTIVATE_VPN allow")
        poll(10_000, "VPN consent") { VpnService.prepare(ctx) == null }
    }

    private fun tunUp() = NetworkInterface.getNetworkInterfaces().asSequence().any { ni ->
        ni.inetAddresses.asSequence().any { it.hostAddress == "10.243.42.42" }
    }

    private fun nothingLeft() =
        status().phase == Phase.OFF && Tincd.pids(phoneDir).isEmpty() && !tunUp()

    private fun editConf(dir: File, edit: (String) -> String) {
        File(dir, "tinc.conf").apply { writeText(edit(readText())) }
    }

    @Test
    fun meshComesUp() {
        freshDirs(withPhone = true)
        // Like most configs, no Port. tinc's default 655 is not for apps.
        editConf(phoneDir) { it.replace("Port = 12655\n", "") }
        gate = Tincd(ctx, gateDir).also { it.start() }
        allowVpn()

        thread(isDaemon = true) {
            runBlocking { TincrVpnService.status.collect { seen.add(it.phase) } }
        }
        poll(10_000, "watching the service") { seen.isNotEmpty() }
        // The stop arrives while tincd is still on its way up.
        start()
        stop()
        poll(20_000, "nothing left of the stopped start") { Phase.STARTING in seen && nothingLeft() }
        File(phoneDir, "tincd.log").delete()

        bringUpAndCheck()
        stop()
        poll(20_000, "nothing left after stop") { nothingLeft() }
    }

    // tincd's DNSForward list as it last printed it.
    private fun forwardList(): List<String>? =
        File(phoneDir, "tincd.log").takeIf { it.isFile }?.readLines()
            ?.lastOrNull { "DNSForward: " in it && " -> " in it }
            ?.substringAfterLast(" -> ")?.trim()?.split(' ')

    // The resolvers of each network that is not a VPN, as tincd prints them.
    @Suppress("DEPRECATION") // allNetworks: every network, not just the default
    private fun resolversBelow(): List<List<String>> {
        val cm = ctx.getSystemService(ConnectivityManager::class.java)
        return cm.allNetworks.filter { n ->
            cm.getNetworkCapabilities(n)?.let {
                it.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
                    it.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            } == true
        }.map { n ->
            cm.getLinkProperties(n)?.dnsServers.orEmpty()
                .map { if (it is Inet6Address) "[${it.hostAddress}]:53" else "${it.hostAddress}:53" }
        }.filter { it.isNotEmpty() }
    }

    // An OnDemand phone, and a gate whose tun answers pings.
    @Test
    fun sleepsAndWakes() {
        freshDirs(withPhone = true)
        editConf(gateDir) { it.replace("DeviceType = dummy", "DeviceType = fd\nDevice = @tincr-gate-tun") }
        // tincd answers *.mesh itself and forwards other names to the
        // resolvers the app pushes. No route covers the DNS address.
        editConf(phoneDir) { it + "OnDemand = yes\nIdleTimeout = 5\n" }
        File(phoneDir, "vpn.conf").appendText("dns 43::53\ndomain mesh\n")
        val responder = IcmpEcho("tincr-gate-tun").also { echo = it }
        val gate = Tincd(ctx, gateDir).also { gate = it }
        gate.start()
        assertTrue("gate took the echo tun", responder.handOver { gate.alive })

        allowVpn()
        // For the Always-on VPN app the default network is the VPN itself.
        shell("settings put secure always_on_vpn_app ${ctx.packageName}")
        start()
        poll(30_000, "asleep after start") { status().phase == Phase.ASLEEP }
        poll(10_000, "DNSForward = resolvers of a network below the VPN, have ${resolversBelow()}") {
            forwardList()?.let { it in resolversBelow() } == true
        }

        // Netd applies the VPN's uid routing after establish(). Until
        // then the shell's packet leaves through wlan0.
        poll(20_000, "shell traffic routed into the VPN") {
            shell("ip route get 42::1").contains(" dev tun")
        }
        // gate.mesh resolves from hosts/gate while tincd sleeps, also the way
        // apps ask, who skip IPv6 addresses if there seems to be no IPv6.
        val apks = "${ctx.packageCodePath}:${InstrumentationRegistry.getInstrumentation().context.packageCodePath}"
        val lookup = shell("env CLASSPATH=$apks app_process / io.github.tincr.Lookup gate")
        assertTrue(lookup, "42::1" in lookup)
        // The one packet has to wake tincd and survive until the tunnel is up.
        val ping = shell("ping6 -c 1 -W 10 gate")
        assertTrue(ping, " 1 received" in ping)
        poll(30_000, "asleep again after the idle timeout") {
            status().phase == Phase.ASLEEP && File(phoneDir, "tincd.log").readText().contains("Waking up: ")
        }

        val pid = Tincd.pids(phoneDir).single()
        Process.sendSignal(pid, 9)
        // Young, it turns the VPN off. After a minute it is started again.
        poll(20_000, "the service noticed that tincd died") {
            val s = status()
            val again = Tincd.pids(phoneDir).let { it.isNotEmpty() && pid !in it }
            if (s.phase == Phase.OFF) s.error.orEmpty().startsWith("tincd exited") else again
        }
    }

    // Phone side starts empty and is provisioned purely from an
    // invitation issued by gate, Ifconfig/Route included.
    @Test
    fun joinThenMesh() {
        freshDirs(withPhone = false)
        File(gateDir, "hosts/phone").delete()
        gate = Tincd(ctx, gateDir).also { it.start() }
        poll(10_000, "gate control socket") { File(gateDir, "tincd.pid").isFile }

        val url = tinc(gateDir, "invite", "phone").lines().first { it.startsWith("127.0.0.1:") }.trim()
        val inv = File(gateDir, "invitations").listFiles()!!.single { it.name != "ed25519_key.priv" }
        // Stands in for an invitation-created hook on the inviter.
        inv.writeText(
            inv.readText().replaceFirst("#--", "Ifconfig = 10.243.42.42/16\nRoute = 10.243.0.0/16\n#--"),
        )

        val joiner = Joiner.get(ctx)
        joiner.open("tinc://join/$url")
        joiner.start()
        poll(10_000, "end of the join") { joiner.state.value.step == JoinStep.IDLE }
        assertTrue("${joiner.state.value}", joiner.state.value.joined)

        assertTrue(File(phoneDir, "tinc.conf").readText().contains("ConnectTo = gate"))
        assertTrue(File(phoneDir, "vpn.conf").readText() == "inviter gate\naddress 10.243.42.42/16\nroute 10.243.0.0/16\n")
        assertTrue(File(gateDir, "hosts/phone").isFile)
        bringUpAndCheck()

        // Leaving with the VPN on. A start right behind it finds no network.
        joiner.leave()
        start()
        poll(20_000, "nothing left of the network") { joiner.state.value.step == JoinStep.IDLE && nothingLeft() }
        assertTrue("${joiner.state.value}", !joiner.state.value.joined && !phoneDir.exists())
    }

    private fun bringUpAndCheck() {
        // The UDP path shows only in debug lines.
        editConf(phoneDir) { it + "LogLevel = 2\n" }
        allowVpn()
        start()

        val phoneLog = File(phoneDir, "tincd.log")
        val gateLog = File(gateDir, "tincd.log")
        fun log(f: File) = if (f.isFile) f.readText() else ""

        poll(30_000, "meta connection") {
            log(phoneLog).contains("Node gate became reachable") &&
                log(gateLog).contains("Node phone became reachable")
        }
        poll(30_000, "UDP path") {
            log(phoneLog).contains("UDP address of gate confirmed")
        }
        poll(30_000, "tun device") { tunUp() }
        assertTrue(log(phoneLog).contains("Ready"))
        poll(10_000, "dump nodes over control socket") { TincCtl(phoneDir).nodes()["gate"] == true }
    }

    // ACTION_STOP is asynchronous; the next test's freshDirs must not
    // pull the dir out from under a still running phone tincd.
    @After
    fun tearDown() {
        shell("settings delete secure always_on_vpn_app")
        stop()
        gate?.stop()
        echo?.close()
        poll(20_000, "no tincd left") { status().phase == Phase.OFF && Tincd.pids().isEmpty() }
    }
}

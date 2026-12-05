package io.thalheim.tincr.ondemand

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.graphics.drawable.Icon
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.VpnService
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.util.Log
import java.io.File
import java.io.IOException
import java.util.concurrent.Executors
import kotlin.concurrent.thread

// Starts tincd once when switched on; tincd itself sleeps while idle.
// Start and stop run in order on one worker thread.
class OnDemandService : VpnService() {
    companion object {
        private const val ACTION_STOP = "io.thalheim.tincr.ondemand.STOP"
        private const val TAG = "tincr-ondemand"
        private const val CHANNEL = "vpn"
        private val worker = Executors.newSingleThreadExecutor()
        // DNSForward updates for tincd, applied in order.
        private val dnsPusher = Executors.newSingleThreadExecutor()

        @Volatile
        var running = false
            private set

        @Volatile
        var stopping = false
            private set

        // Last reason the VPN went off by itself, for the UI.
        @Volatile
        var error: String? = null
            private set

        // Something the app adjusted on start, for the UI.
        @Volatile
        var notice: String? = null
            private set

        @Volatile
        private var instance: OnDemandService? = null

        // Always-on with "Block connections without VPN": traffic outside the
        // VPN's routes is dropped. Only a live service can ask.
        val lockdown: Boolean
            get() = instance?.isLockdownEnabled == true

        fun start(context: Context) {
            Log.i(TAG, "switching on")
            context.startForegroundService(Intent(context, OnDemandService::class.java))
        }

        fun stop(context: Context) {
            context.startService(Intent(context, OnDemandService::class.java).setAction(ACTION_STOP))
        }
    }

    private var tun: ParcelFileDescriptor? = null
    private var daemon: Tincd? = null

    @Volatile
    private var fdServer: TunFdServer? = null
    private var netCallback: ConnectivityManager.NetworkCallback? = null

    @Volatile
    private var keepalive: Keepalive? = null
    private val wakeLock by lazy {
        getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "tincr:wake")
            .apply { setReferenceCounted(false) }
    }

    override fun onCreate() {
        super.onCreate()
        instance = this
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            turnOff(startId, null)
            return START_NOT_STICKY
        }
        if (intent?.action == Keepalive.ACTION) {
            keepalive?.let { k -> thread(name = "tincr-keepalive") { k.fire() } }
            return START_STICKY
        }
        Log.i(TAG, "start command")
        // Refused e.g. while the VPN grant is not visible to the FGS check yet:
        // report it instead of crashing the app with the switch stuck on Off.
        try {
            startForeground(1, notification())
        } catch (e: RuntimeException) {
            Log.w(TAG, "startForeground refused", e)
            error = "Could not start: ${e.message}"
            stopSelf(startId)
            return START_NOT_STICKY
        }
        running = true
        error = null
        worker.execute { startVpn(startId) }
        return START_STICKY
    }

    override fun onRevoke() = turnOff(null, "VPN permission revoked")

    override fun onDestroy() {
        instance = null
        worker.execute {
            if (daemon != null) {
                stopVpn()
                running = false
            }
        }
        super.onDestroy()
    }

    private fun startVpn(startId: Int) {
        if (daemon != null) return
        running = true
        try {
            // A stop queued before this start removed the notification.
            startForeground(1, notification())
            launch(startId)
        } catch (e: IOException) {
            fail(startId, "start failed: ${e.message}")
        } catch (e: RuntimeException) {
            Log.w(TAG, "start failed", e)
            fail(startId, "start failed: ${e.message}")
        }
    }

    private fun launch(startId: Int) {
        val settings = Settings(this)
        val dir = settings.dir
        if (!File(dir, "tinc.conf").isFile) return fail(startId, "No config imported")
        val peers = settings.peers.ifEmpty { TincConf.connectTo(dir) }
        if (peers.isEmpty()) return fail(startId, "No peers to dial")
        TincConf.enforce(dir, peers, settings.idleSeconds)

        val config = NetworkConfig.load(dir)
        val tun = establish(config) ?: return fail(startId, "VPN permission missing")
        this.tun = tun
        val server = TunFdServer(TincConf.TUN_SOCKET, tun.fileDescriptor).also { fdServer = it }
        val runner = Tincd(this, dir).also { daemon = it }
        val port = TincConf.port(dir)
        val options = if (TincConf.needsUnprivilegedPort(port)) {
            notice = "Port ${port ?: "unset (655)"} is not allowed for apps; using a random port."
            Log.i(TAG, notice!!)
            listOf("Port=0")
        } else {
            notice = null
            emptyList()
        }
        // A wake (by our own traffic or the relay's doorbell) holds the CPU
        // for the few seconds the meta connection takes to come up.
        runner.start(options, onWake = { wakeLock.acquire(10_000) }) { code ->
            worker.execute { if (daemon === runner) fail(null, "tincd exited ($code)") }
        }
        val served = server.serveOnce(30_000) { runner.alive }
        fdServer = null
        // A user stop closed the server; its queued job cleans up.
        if (stopping) return
        if (!served) return fail(startId, "tincd did not take the tun device")
        watchNetwork(dir)
        keepalive = Keepalive(this, dir).also { it.schedule() }
    }

    private fun establish(config: NetworkConfig): ParcelFileDescriptor? =
        Builder()
            .setSession("tincr on-demand")
            .setMtu(config.mtu)
            // tincd runs under our UID. Its own sockets must not loop into the tun.
            .addDisallowedApplication(packageName)
            .apply {
                config.addresses.forEach { addAddress(it.address, it.prefix) }
                config.routes.forEach { addRoute(it.address, it.prefix) }
                config.dnsServers.forEach { addDnsServer(it) }
                config.searchDomains.forEach { addSearchDomain(it) }
            }
            .establish()

    // Follows our default network, which is the one below the VPN (our UID
    // bypasses it). When it changes, tincd redials past its backoff (asleep,
    // it moves its doorbell to the closest relay) and forwards DNS to the new
    // network's resolvers. A callback for all networks plus a read of
    // activeNetwork missed cellular -> Wi-Fi: Wi-Fi's onAvailable comes before
    // it becomes the default, cellular stays up, and the later switch raised
    // no callback, so tincd kept the carrier's resolvers.
    private fun watchNetwork(dir: File) {
        val cb = object : ConnectivityManager.NetworkCallback() {
            private var current: Network? = null

            override fun onAvailable(network: Network) {
                current = network
                thread(name = "tincr-retry") { TincCtl(dir).use { it.request(TincCtl.REQ_RETRY) } }
            }

            // Follows every onAvailable, with this network's properties.
            override fun onLinkPropertiesChanged(network: Network, lp: LinkProperties) =
                pushDns(dir, "network $network", resolvers(lp))

            override fun onLost(network: Network) {
                if (network != current) return
                current = null
                pushDns(dir, "network $network lost", emptyList())
            }
        }
        getSystemService(ConnectivityManager::class.java).registerDefaultNetworkCallback(cb)
        netCallback = cb
    }

    // Link-local servers are skipped: tincd takes no scope id.
    private fun resolvers(lp: LinkProperties): List<String> =
        lp.dnsServers.filterNot { it.isLinkLocalAddress }.mapNotNull { it.hostAddress }

    // The VPN gets every lookup of the phone (no split DNS); tincd answers its
    // DNSSuffix and forwards the rest to the resolvers of the network below.
    // A no-op without DNSAddress.
    private fun pushDns(dir: File, why: String, servers: List<String>) {
        dnsPusher.execute {
            Log.i(TAG, "DNS resolvers for tincd ($why): ${servers.ifEmpty { listOf("none") }.joinToString(" ")}")
            val ok = TincCtl(dir).use { it.request(TincCtl.REQ_DNS_FORWARD, *servers.toTypedArray()) }
            if (!ok) Log.w(TAG, "tincd did not take the DNS resolvers (no DNSAddress, or not reachable)")
        }
    }

    // The one way off: UI, notification action, revoke and tincd death.
    private fun turnOff(startId: Int?, reason: String?) {
        stopping = running
        fdServer?.close() // unblocks a start still waiting for tincd
        worker.execute { fail(startId, reason) }
    }

    private fun fail(startId: Int?, reason: String?) {
        reason?.let { Log.w(TAG, it) }
        error = reason
        stopVpn()
        running = false
        stopping = false
        stopForeground(STOP_FOREGROUND_REMOVE)
        // A later start keeps the service alive.
        if (startId != null) stopSelf(startId) else stopSelf()
    }

    private fun stopVpn() {
        keepalive?.cancel()
        keepalive = null
        netCallback?.let { getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(it) }
        netCallback = null
        fdServer?.close()
        fdServer = null
        // Without a child this still reaps orphans of a killed app process.
        val d = daemon ?: Tincd(this, Settings(this).dir)
        daemon = null
        d.stop()
        tun?.close()
        tun = null
    }

    private fun notification(): Notification {
        getSystemService(NotificationManager::class.java).createNotificationChannel(
            NotificationChannel(CHANNEL, "VPN", NotificationManager.IMPORTANCE_LOW)
        )
        val off = PendingIntent.getService(
            this, 0,
            Intent(this, OnDemandService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL)
            .setContentTitle("tincr on-demand is on")
            .setContentText("tinc connects when traffic needs it")
            .setSmallIcon(android.R.drawable.ic_lock_lock)
            .setOngoing(true)
            .setContentIntent(open)
            .addAction(
                Notification.Action.Builder(
                    Icon.createWithResource(this, android.R.drawable.ic_menu_close_clear_cancel),
                    "Turn off", off,
                ).build()
            )
            .build()
    }
}

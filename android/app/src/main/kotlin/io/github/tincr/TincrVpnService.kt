package io.github.tincr

import android.app.AlarmManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.TrafficStats
import android.net.VpnService
import android.os.Build
import android.os.Handler
import android.os.HandlerThread
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.os.Process
import android.os.SystemClock
import android.provider.Settings
import android.system.Os
import android.system.OsConstants
import android.telephony.TelephonyManager
import android.util.Log
import io.github.tincr.VpnCore.Action
import io.github.tincr.VpnCore.Event
import io.github.tincr.WakeLocks.Purpose
import java.io.File
import java.io.FileDescriptor
import java.io.IOException
import java.io.PrintWriter
import java.net.InetAddress
import java.net.InetSocketAddress
import kotlin.concurrent.thread
import kotlinx.coroutines.android.asCoroutineDispatcher
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.runBlocking

data class VpnStatus(
    val phase: VpnCore.Phase = VpnCore.Phase.OFF,
    // Why the VPN went off by itself.
    val error: String? = null,
)

// Turns what Android and tincd do into events for VpnCore and carries
// out its actions. Nothing is decided here.
class TincrVpnService : VpnService() {
    companion object {
        const val ACTION_STOP = "io.github.tincr.STOP"
        const val ACTION_REFRESH = "io.github.tincr.REFRESH"
        const val ACTION_KEEPALIVE = "io.github.tincr.KEEPALIVE"
        private const val TAG = "tincr"
        private const val CHANNEL = "tincr-vpn"
        private const val TUN_SOCKET = "tincr-tun"
        private const val PREFS = "vpn"
        private const val ENABLED = "enabled"
        private val BELOW = listOf(
            NetworkCapabilities.NET_CAPABILITY_INTERNET,
            NetworkCapabilities.NET_CAPABILITY_NOT_VPN,
        )

        // Shared by all instances: a service that Android destroys has
        // shut down before its successor starts.
        private val worker = HandlerThread("tincr-vpn").apply { start() }
        private val handler = Handler(worker.looper)

        private val published = MutableStateFlow(VpnStatus())
        val status: StateFlow<VpnStatus> = published

        // The service that runs, only the worker reads and writes it.
        private var current: TincrVpnService? = null

        // Turns the VPN off and runs `change`. Every start goes through the
        // worker too, so none can come in between.
        fun whileStopped(context: Context, change: () -> Unit) = runBlocking(handler.asCoroutineDispatcher()) {
            current?.dispatch(Event.Stop)
            Tincd.reap(context.networkDir)
            // Android may still bring back a killed service.
            remember(context, false)
            change()
            published.value = VpnStatus()
        }

        private fun prefs(context: Context) = context.getSharedPreferences(PREFS, MODE_PRIVATE)

        // Whether the user wants the VPN on. Outlives the process.
        fun wanted(context: Context) = prefs(context).getBoolean(ENABLED, false)

        fun remember(context: Context, on: Boolean) {
            prefs(context).edit().putBoolean(ENABLED, on).commit()
        }
    }

    private val dir by lazy { networkDir }

    // From here to the alarm, only the worker thread reads and writes.
    private lateinit var core: VpnCore
    private var tun: ParcelFileDescriptor? = null
    private var daemon: Tincd? = null
    private var fdServer: TunFdServer? = null
    private var netCallback: ConnectivityManager.NetworkCallback? = null

    // Counts launches and shutdowns. What an earlier tincd still
    // reports is dropped.
    private var generation = 0

    // The newest start the worker has seen. Stopping with it leaves a
    // service alone that got a start since.
    private var seenStartId = 0

    private val check = Runnable { dispatch(Event.CheckDue) }

    private val stats = StatsRecorder(object : StatsRecorder.Phone {
        override fun time() = System.currentTimeMillis() / 1000
        override fun clock() = SystemClock.elapsedRealtime()
        override fun screenOn() = getSystemService(PowerManager::class.java).isInteractive
        override fun bytes() = Process.myUid().let { TrafficStats.getUidRxBytes(it) + TrafficStats.getUidTxBytes(it) }
        override fun app(protocol: String, local: String, remote: String) = try {
            owner(protocol, local, remote)
        } catch (e: RuntimeException) {
            Log.w(TAG, "no app for $local", e)
            null
        }
    })

    private val locks = WakeLocks()
    private val wakeLock by lazy {
        getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "tincr:wake")
            .apply { setReferenceCounted(false) }
    }
    private val keepaliveAlarm by lazy {
        PendingIntent.getService(
            this, 1,
            Intent(this, TincrVpnService::class.java).setAction(ACTION_KEEPALIVE),
            PendingIntent.FLAG_IMMUTABLE,
        )
    }

    override fun onCreate() {
        super.onCreate()
        handler.post {
            core = VpnCore(wanted(this))
            current = this
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val event = when {
            intent == null -> Event.Resume
            intent.action == ACTION_STOP -> Event.Stop
            intent.action == ACTION_REFRESH -> Event.Refresh
            intent.action == ACTION_KEEPALIVE -> {
                // The alarm only holds the CPU until this returns.
                hold(Purpose.CHECK, Doorbell.CHECK_LOCK_MS)
                Event.Alarm
            }
            // Android wants the notification within 5 s of the start,
            // and the worker may be busy stopping the previous tincd.
            else -> foreground()?.let { Event.Failed(it) } ?: Event.Start
        }
        handler.post {
            seenStartId = startId
            dispatch(event)
        }
        return if (event == Event.Stop) START_NOT_STICKY else START_STICKY
    }

    override fun onRevoke() = post(Event.Revoked)

    override fun onDestroy() {
        post(Event.Destroyed)
        handler.post { if (current === this) current = null }
        super.onDestroy()
    }

    // For adb, see docs/ANDROID.md. Android asks for the DUMP permission.
    override fun dump(fd: FileDescriptor, writer: PrintWriter, args: Array<String>?) {
        try {
            if (args?.firstOrNull() == "log") DaemonLog(dir).copyTo(writer) else writer.println(StatsFile(dir).export())
        } catch (e: IOException) {
            // A log that is rotated just now. Thrown, it ends the app.
            writer.println(e)
        }
    }

    private fun post(event: Event) {
        handler.post { dispatch(event) }
    }

    // For the threads of one launch.
    private fun post(launch: Int, event: Event) {
        handler.post { if (launch == generation) dispatch(event) }
    }

    private fun dispatch(event: Event) {
        core.step(event, SystemClock.elapsedRealtime()).forEach(::perform)
        stats.step(event)?.let { StatsFile(dir).append(it) }
    }

    private fun owner(protocol: String, local: String, remote: String): String? {
        if (Build.VERSION.SDK_INT < 29) return null
        val number = when (protocol) {
            "TCP" -> OsConstants.IPPROTO_TCP
            "UDP" -> OsConstants.IPPROTO_UDP
            else -> return null
        }
        val uid = getSystemService(ConnectivityManager::class.java)
            .getConnectionOwnerUid(number, socketAddress(local), socketAddress(remote))
        if (!Process.isApplicationUid(uid)) return null
        // Of apps that share a UID, one the user can open.
        val apps = packageManager.getPackagesForUid(uid) ?: return null
        return apps.find { packageManager.getLaunchIntentForPackage(it) != null } ?: apps.firstOrNull()
    }

    // Both parts are numbers: no lookup.
    private fun socketAddress(text: String) = InetSocketAddress(
        InetAddress.getByName(text.substringBeforeLast(':').trim('[', ']')), text.substringAfterLast(':').toInt(),
    )

    private fun perform(action: Action) {
        when (action) {
            Action.Launch -> launch()
            Action.Shutdown -> shutdown()
            is Action.Report ->
                if (TincCtl(dir).result(TincCtl.REQ_RETRY, action.networkId) == null) {
                    post(Event.Unsent(action))
                }
            // -2: tincd has no DNSAddress, and nothing to forward.
            is Action.Forward -> {
                val result = TincCtl(dir).result(TincCtl.REQ_DNS_FORWARD, *action.dns.toTypedArray())
                Log.i(TAG, "resolvers below the VPN: ${action.dns} ($result)")
                if (result == null) post(Event.Unsent(action))
            }
            // tincd checks its doorbell now and says when it wants the
            // next check. Its own timer does not run while the phone sleeps.
            Action.Keepalive -> post(Event.Answer(TincCtl(dir).result(TincCtl.REQ_KEEPALIVE)))
            // Does not count time the phone is suspended, nor wake it.
            is Action.CheckLater -> {
                handler.removeCallbacks(check)
                handler.postDelayed(check, action.millis)
            }
            is Action.SetAlarm -> getSystemService(AlarmManager::class.java).setAndAllowWhileIdle(
                AlarmManager.ELAPSED_REALTIME_WAKEUP,
                SystemClock.elapsedRealtime() + action.millis,
                keepaliveAlarm,
            )
            is Action.Hold -> hold(action.purpose, action.millis)
            is Action.Release -> synchronized(locks) {
                need(locks.release(action.purpose, SystemClock.elapsedRealtime()))
            }
            is Action.Remember -> remember(this, action.enabled)
            is Action.Publish -> {
                val up = action.phase == VpnCore.Phase.ON || action.phase == VpnCore.Phase.ASLEEP
                published.value = VpnStatus(action.phase, action.error)
                if (up) getSystemService(NotificationManager::class.java).notify(1, notification())
            }
            Action.Finish -> {
                stopForeground(STOP_FOREGROUND_REMOVE)
                stopSelf(seenStartId)
            }
        }
    }

    // The main thread takes the alarm's lock, the worker all others.
    private fun hold(purpose: Purpose, millis: Long) = synchronized(locks) {
        need(locks.hold(purpose, millis, SystemClock.elapsedRealtime()))
    }

    private fun need(millis: Long) {
        if (millis > 0) wakeLock.acquire(millis) else if (wakeLock.isHeld) wakeLock.release()
    }

    // In the foreground for as long as tincd runs: Doze closes the
    // sockets of anything else, tincd's doorbell included. Returns why
    // Android refused.
    private fun foreground(): String? = try {
        startForeground(1, notification())
        null
    } catch (e: RuntimeException) {
        Log.w(TAG, "startForeground refused", e)
        "Android did not let the VPN run: ${e.message}"
    }

    private fun launch() {
        val launch = ++generation
        val failure = try {
            tryLaunch(launch)
        } catch (e: IOException) {
            "Could not start: ${e.message}"
        } catch (e: RuntimeException) {
            Log.w(TAG, "start failed", e)
            "Could not start: ${e.message}"
        }
        failure?.let { post(launch, Event.Failed(it)) }
    }

    private fun tryLaunch(launch: Int): String? {
        // A stop queued before this start removed the notification.
        foreground()?.let { return it }
        if (!File(dir, "tinc.conf").isFile) return "This phone has not joined a network yet."
        val config = NetworkConfig.load(dir).let { if (privateDns()) it.withoutDns() else it }
        // Null without consent, and while another app is the Always-on VPN.
        val tun = establish(config) ?: return "Android did not hand out the VPN."
        this.tun = tun
        val server = TunFdServer(TUN_SOCKET, tun.fileDescriptor).also { fdServer = it }
        val tincd = Tincd(
            this, dir,
            onLine = { post(launch, Event.Line(it)) },
            onExit = { post(launch, Event.Exited(it)) },
        ).also { daemon = it }
        val underlay = Underlay(config.dnsServers)
        // Callbacks run on this thread, so after the launch. One lost
        // while readNetworks runs is then still reported.
        watchNetwork(underlay)
        readNetworks(underlay)
        val pick = underlay.pick()
        dispatch(Event.Underlay(pick?.network, pick?.dns.orEmpty()))
        dispatch(Event.Launched)
        tincd.start(TincConf.options(dir) + config.dnsOptions + listOfNotNull(pick?.let { "NetworkId=${it.network.id}" }))
        // tincd connects to @tincr-tun and receives the tun fd.
        thread(name = "tincr-tun") {
            if (!server.serveOnce(30_000) { tincd.alive }) {
                post(launch, Event.Failed("tincd did not take the tun device."))
            }
        }
        HostsJob.schedule(this)
        return null
    }

    // Android then asks only this provider, but cannot reach it through a
    // VPN that has a DNS server: no website would open.
    private fun privateDns() = Settings.Global.getString(contentResolver, "private_dns_mode") == "hostname"

    private fun establish(config: NetworkConfig): ParcelFileDescriptor? =
        Builder()
            .setSession("tincr")
            .setMtu(config.mtu)
            // tincd runs under our UID. Its own sockets must not loop into the tun.
            .addDisallowedApplication(packageName)
            // Only the mesh is routed, so apps may bind to a network
            // below the VPN. Wireless Android Auto does, to reach the
            // car's hotspot.
            .allowBypass()
            // Without an address of a family Android blocks all of it.
            .allowFamily(OsConstants.AF_INET)
            .allowFamily(OsConstants.AF_INET6)
            .apply {
                config.addresses.forEach { addAddress(it.address, it.prefix) }
                config.routes.forEach { addRoute(it.address, it.prefix) }
                config.dnsServers.forEach {
                    addDnsServer(it)
                    // Without a route Android asks it over the Wi-Fi.
                    addRoute(it, if (':' in it) 128 else 32)
                }
                // Without a route to 2000:: Android gives apps no IPv6
                // addresses. Nothing is sent there.
                if (config.dnsServers.isNotEmpty() && config.addresses.any { ':' in it.address }) addRoute("2000::", 128)
                config.searchDomains.forEach { addSearchDomain(it) }
            }
            .establish()

    // tincd wants the network at its start, before any callback runs.
    @Suppress("DEPRECATION")
    private fun readNetworks(underlay: Underlay) {
        val cm = getSystemService(ConnectivityManager::class.java)
        for (network in cm.allNetworks) {
            val caps = cm.getNetworkCapabilities(network) ?: continue
            val props = cm.getLinkProperties(network) ?: continue
            if (!BELOW.all(caps::hasCapability)) continue
            underlay.link(network.networkHandle, link(caps))
            underlay.properties(network, props)
        }
    }

    private fun Underlay.properties(network: Network, props: LinkProperties) {
        resolvers(network.networkHandle, props.dnsServers, props.interfaceName?.let(Os::if_nametoindex) ?: 0)
        routers(network.networkHandle, props.routes.filter { it.isDefaultRoute }.mapNotNull { it.gateway }.filterNot { it.isAnyLocalAddress })
    }

    private fun link(caps: NetworkCapabilities) = Underlay.Link(
        wifi = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI),
        cellular = caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR),
        ethernet = caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET),
        validated = caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED),
        operator = getSystemService(TelephonyManager::class.java)?.networkOperator,
    )

    private fun watchNetwork(underlay: Underlay) {
        val cb = object : ConnectivityManager.NetworkCallback() {
            // Follows every onAvailable since API 26, and repeats for
            // changes that do not matter here, such as signal strength.
            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                underlay.link(network.networkHandle, link(caps))
                picked()
            }

            override fun onLinkPropertiesChanged(network: Network, props: LinkProperties) {
                underlay.properties(network, props)
                picked()
            }

            override fun onLost(network: Network) {
                underlay.lost(network.networkHandle)
                picked()
            }

            private fun picked() {
                val pick = underlay.pick()
                dispatch(Event.Underlay(pick?.network, pick?.dns.orEmpty()))
            }
        }
        val below = NetworkRequest.Builder()
            .apply { BELOW.forEach(::addCapability) }
            .build()
        getSystemService(ConnectivityManager::class.java).registerNetworkCallback(below, cb, handler)
        netCallback = cb
    }

    private fun shutdown() {
        generation++
        handler.removeCallbacks(check)
        getSystemService(AlarmManager::class.java).cancel(keepaliveAlarm)
        netCallback?.let {
            getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(it)
        }
        netCallback = null
        // Unblocks a tincd that still waits for the tun fd.
        fdServer?.close()
        fdServer = null
        // Without a child this still stops the tincd of a dead process.
        (daemon ?: Tincd(this, dir)).stop()
        daemon = null
        tun?.close()
        tun = null
        synchronized(locks) {
            locks.clear()
            need(0)
        }
    }

    private fun notification(): Notification {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL, "VPN", NotificationManager.IMPORTANCE_LOW)
        )
        val open = PendingIntent.getActivity(
            this, 2, Intent(this, MainActivity::class.java), PendingIntent.FLAG_IMMUTABLE,
        )
        val stop = PendingIntent.getService(
            this, 3, Intent(this, TincrVpnService::class.java).setAction(ACTION_STOP), PendingIntent.FLAG_IMMUTABLE,
        )
        return Notification.Builder(this, CHANNEL)
            .setContentTitle(NetworkConfig.load(dir).network ?: "tincr")
            .setContentText(
                getString(
                    when (status.value.phase) {
                        VpnCore.Phase.ON -> R.string.vpn_on
                        VpnCore.Phase.ASLEEP -> R.string.vpn_sleeping
                        else -> R.string.vpn_starting
                    },
                ),
            )
            .setSmallIcon(R.drawable.ic_mesh)
            .setColor(getColor(R.color.icon_background))
            .setContentIntent(open)
            .addAction(Notification.Action.Builder(null, getString(R.string.turn_off), stop).build())
            .setOngoing(true)
            .setShowWhen(false)
            .build()
    }
}

package io.thalheim.tincr

import android.app.AlarmManager
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.VpnService
import android.os.ParcelFileDescriptor
import android.os.PowerManager
import android.os.SystemClock
import android.telephony.TelephonyManager
import android.util.Log
import io.thalheim.tincr.WakeLocks.Purpose
import java.io.File
import java.util.concurrent.Executors
import java.util.concurrent.RejectedExecutionException
import kotlin.concurrent.thread

class TincrVpnService : VpnService() {
    companion object {
        const val ACTION_STOP = "io.thalheim.tincr.STOP"
        const val ACTION_KEEPALIVE = "io.thalheim.tincr.KEEPALIVE"
        private const val TAG = "tincr"
        private const val CHANNEL = "tincr-vpn"
        private const val TUN_SOCKET = "tincr-tun"

        @Volatile
        var running = false
            private set

        @Volatile
        private var starting = false
    }

    private var tun: ParcelFileDescriptor? = null
    private var daemon: Tincd? = null
    private var netCallback: ConnectivityManager.NetworkCallback? = null
    private var fdServer: TunFdServer? = null

    @Volatile
    private var confDir: File? = null

    // One thread: tincd has to see the network ids in callback order.
    private val ctl = Executors.newSingleThreadExecutor()

    // A late callback may find the service destroyed.
    private fun later(request: () -> Unit) {
        try {
            ctl.execute(request)
        } catch (e: RejectedExecutionException) {
        }
    }

    private val wakeLock by lazy {
        getSystemService(PowerManager::class.java)
            .newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "tincr:wake")
            .apply { setReferenceCounted(false) }
    }
    private val locks = WakeLocks()

    private fun hold(purpose: Purpose, millis: Long) = synchronized(locks) {
        need(locks.hold(purpose, millis, SystemClock.elapsedRealtime()))
    }

    private fun release(purpose: Purpose) = synchronized(locks) {
        need(locks.release(purpose, SystemClock.elapsedRealtime()))
    }

    private fun need(millis: Long) {
        if (millis > 0) wakeLock.acquire(millis) else if (wakeLock.isHeld) wakeLock.release()
    }

    private val keepaliveAlarm by lazy {
        PendingIntent.getService(
            this, 1,
            Intent(this, TincrVpnService::class.java).setAction(ACTION_KEEPALIVE),
            PendingIntent.FLAG_IMMUTABLE,
        )
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopVpn()
            // A start that came in since keeps the service.
            stopSelf(startId)
            return START_NOT_STICKY
        }
        if (intent?.action == ACTION_KEEPALIVE) {
            // A late alarm must not start a VPN the user stopped, now or
            // when Android recreates a sticky service.
            if (!running) {
                // Stopping now would take a start in progress with it.
                if (starting) return START_STICKY
                stopSelf(startId)
                return START_NOT_STICKY
            }
            // The alarm only holds the CPU until this returns.
            hold(Purpose.CHECK, Doorbell.CHECK_LOCK_MS)
            later { keepalive() }
            return START_STICKY
        }
        // In the foreground for as long as tincd runs: Doze closes the
        // sockets of anything else, tincd's doorbell included.
        startForeground(1, notification())
        starting = true
        thread(name = "tincr-start") {
            try {
                startVpn()
            } finally {
                starting = false
            }
        }
        return START_STICKY
    }

    private fun startVpn() {
        if (daemon != null) return
        val config = NetworkConfig.load(File(filesDir, "networks/default"))
        val tun = establishWithRetry(config) ?: run {
            Log.e(TAG, "establish() returned null (VPN permission revoked?)")
            stopSelf()
            return
        }
        this.tun = tun

        val server = TunFdServer(TUN_SOCKET, tun.fileDescriptor).also { fdServer = it }
        val runner = Tincd(this, config.dir, config.logLevel, ::onDaemonLine).also { daemon = it }
        runner.start(TincConf.options(config.dir))
        // tincd connects to @tincr-tun and receives the tun fd.
        val served = server.serveOnce(30_000) { runner.alive }
        fdServer = null
        if (!served) {
            Log.e(TAG, "tincd never picked up the tun fd")
            stopVpn()
            stopSelf()
            return
        }
        watchNetwork(config)
        confDir = config.dir
        running = true
        keepalive()
    }

    // tincd says it wakes before it does anything else. Without the lock
    // the phone suspends again 100 ms after the packet that rang.
    private fun onDaemonLine(line: String) {
        when (Doorbell.event(line)) {
            Doorbell.Event.WAKE, Doorbell.Event.SLEEP ->
                hold(Purpose.EXCHANGE, Doorbell.EXCHANGE_LOCK_MS)
            // tincd has a new check or search planned: the alarm follows.
            Doorbell.Event.PARKED -> later {
                keepalive()
                release(Purpose.EXCHANGE)
            }
            // Not REQ_KEEPALIVE: it would start the next search at once.
            Doorbell.Event.NO_DOORBELL -> {
                setAlarm(Doorbell.ALARM_FLOOR_SECS * 1000L)
                release(Purpose.EXCHANGE)
            }
            null -> {}
        }
    }

    // Let tincd check its doorbell now, and come back when it wants the
    // next check. tincd's own timer does not run while the phone sleeps.
    private fun keepalive() {
        val dir = confDir ?: return
        // No more alarms for a tincd that died.
        if (daemon?.alive != true) return
        val answer = TincCtl(dir).result(TincCtl.REQ_KEEPALIVE)
        setAlarm(Doorbell.alarmDelayMillis(answer) ?: return)
    }

    // Replaces the alarm that is set.
    private fun setAlarm(delay: Long) {
        synchronized(keepaliveAlarm) {
            // stopVpn may have cancelled the alarm while tincd answered.
            if (!running) return
            getSystemService(AlarmManager::class.java).setAndAllowWhileIdle(
                AlarmManager.ELAPSED_REALTIME_WAKEUP,
                SystemClock.elapsedRealtime() + delay,
                keepaliveAlarm,
            )
        }
    }

    // Retry: consent may land just after service start.
    private fun establishWithRetry(config: NetworkConfig): ParcelFileDescriptor? {
        repeat(5) { attempt ->
            Builder()
                .setSession("tincr")
                .setMtu(config.mtu)
                // tincd runs under our UID. Its own sockets must not loop into the tun.
                .addDisallowedApplication(packageName)
                // Only the mesh is routed, so apps may bind to a network
                // below the VPN. Wireless Android Auto does, to reach the
                // car's hotspot.
                .allowBypass()
                .apply {
                    config.addresses.forEach { addAddress(it.address, it.prefix) }
                    config.routes.forEach { addRoute(it.address, it.prefix) }
                    config.dnsServers.forEach { addDnsServer(it) }
                    config.searchDomains.forEach { addSearchDomain(it) }
                }
                .establish()?.let { return it }
            Log.w(TAG, "establish() null, attempt $attempt")
            Thread.sleep(1000)
        }
        return null
    }

    // On network change tell tincd to redial past its backoff, or asleep
    // to move its doorbell, and which network it is on now.
    private fun watchNetwork(config: NetworkConfig) {
        val cm = getSystemService(ConnectivityManager::class.java)
        val cb = object : ConnectivityManager.NetworkCallback() {
            @Volatile
            private var last: Triple<Network, String, Boolean>? = null

            // Follows every onAvailable since API 26, and repeats for
            // changes that do not matter here, such as signal strength.
            override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) {
                val id = Doorbell.networkId(
                    wifi = caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI),
                    cellular = caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR),
                    operator = getSystemService(TelephonyManager::class.java)?.networkOperator,
                )
                // Validated: a captive portal let us through.
                val seen = Triple(
                    network, id, caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED),
                )
                if (last == seen) return
                last = seen
                retry(id)
            }

            // No successor: tincd must not blame the keepalive interval
            // for a doorbell that went with the network.
            override fun onLost(network: Network) {
                last = null
                retry("")
            }

            private fun retry(id: String) {
                // Asleep, tincd moves its doorbell and logs nothing that
                // takes the lock.
                hold(Purpose.NETWORK, Doorbell.EXCHANGE_LOCK_MS)
                later {
                    // Not up yet: the next callback sends it again.
                    if (TincCtl(config.dir).result(TincCtl.REQ_RETRY, id) == null) last = null
                }
            }
        }
        // The app is excluded from the VPN, so its default network is the
        // one tincd's sockets use.
        cm.registerDefaultNetworkCallback(cb)
        netCallback = cb
    }

    private fun stopVpn() {
        synchronized(keepaliveAlarm) {
            running = false
            confDir = null
            getSystemService(AlarmManager::class.java).cancel(keepaliveAlarm)
        }
        synchronized(locks) {
            locks.clear()
            if (wakeLock.isHeld) wakeLock.release()
        }
        fdServer?.close()
        fdServer = null
        netCallback?.let {
            getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(it)
        }
        netCallback = null
        daemon?.stop()
        daemon = null
        tun?.close()
        tun = null
    }

    override fun onDestroy() {
        stopVpn()
        ctl.shutdown()
        super.onDestroy()
    }

    private fun notification(): Notification {
        val nm = getSystemService(NotificationManager::class.java)
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL, "VPN", NotificationManager.IMPORTANCE_LOW)
        )
        return Notification.Builder(this, CHANNEL)
            .setContentTitle("tincr")
            .setSmallIcon(android.R.drawable.ic_lock_lock)
            .build()
    }
}

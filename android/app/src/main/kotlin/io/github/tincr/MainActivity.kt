package io.github.tincr

import android.content.Intent
import android.net.VpnService
import android.os.Bundle
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts.StartActivityForResult
import com.journeyapps.barcodescanner.ScanContract
import com.journeyapps.barcodescanner.ScanOptions
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import io.github.tincr.VpnCore.Phase
import io.github.tincr.ui.AdvancedScreen
import io.github.tincr.ui.Device
import io.github.tincr.ui.HomeState
import io.github.tincr.ui.JoinScreen
import io.github.tincr.ui.Link
import io.github.tincr.ui.MainScreen
import io.github.tincr.ui.Notice
import io.github.tincr.ui.OnboardingScreen
import io.github.tincr.ui.Tab
import io.github.tincr.ui.TincrTheme
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import androidx.compose.runtime.rememberCoroutineScope
import java.io.File

class MainActivity : ComponentActivity() {
    private val netDir get() = File(filesDir, "networks/default")

    // Answered in onResume, which follows: until then the app may still
    // count as in the background, where a foreground service cannot start.
    private var consentAnswered = false
    private val consent = registerForActivityResult(StartActivityForResult()) { consentAnswered = true }

    // What kept the VPN from starting before the service ran.
    private var refusal by mutableStateOf<Notice?>(null)

    // Set by a `tinc://` deep link or a QR scan, consumed by the join screen.
    private var pendingLink by mutableStateOf<String?>(null)
    private var shown by mutableStateOf(false)
    private val scan = registerForActivityResult(ScanContract()) { r ->
        r.contents?.let { pendingLink = it }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        pendingLink = intent.data?.takeIf { it.scheme == "tinc" }?.toString()
        setContent { TincrTheme { App() } }
        HostsJob.schedule(this)
        // adb/test entry. Consent must be pre-granted via appops.
        if (intent.getBooleanExtra("autostart", false)) {
            prepareAndStart()
        }
    }

    override fun onResume() {
        super.onResume()
        shown = true
        // Android does not report a change of the lockdown setting.
        when (TincrVpnService.status.value.phase) {
            Phase.ON, Phase.ASLEEP -> tell(TincrVpnService.ACTION_REFRESH)
            else -> {}
        }
        if (consentAnswered) {
            consentAnswered = false
            // The grant decides, not the result code.
            if (VpnService.prepare(this) == null) startVpn() else refusal = Notice.Denied
        }
    }

    override fun onPause() {
        shown = false
        super.onPause()
    }

    @Composable
    private fun App() {
        var tab by remember { mutableStateOf(Tab.Home) }
        var advanced by remember { mutableStateOf(false) }
        var log by remember { mutableStateOf("") }
        val status by TincrVpnService.status.collectAsState()
        var nodes by remember { mutableStateOf(emptyMap<String, Boolean>()) }
        var joined by remember { mutableStateOf(File(netDir, "tinc.conf").isFile) }
        var joining by remember { mutableStateOf(false) }
        var joinLink by remember { mutableStateOf("") }
        LaunchedEffect(pendingLink) {
            pendingLink?.let {
                joinLink = it
                joining = true
                pendingLink = null
            }
        }
        var joinBusy by remember { mutableStateOf(false) }
        var joinError by remember { mutableStateOf<String?>(null) }
        val scope = rememberCoroutineScope()
        // Every request makes tincd run, so ask only while someone looks
        // and the answer can change.
        LaunchedEffect(status.phase, shown) {
            if (status.phase != Phase.ON) nodes = emptyMap()
            while (shown) {
                if (status.phase != Phase.ON) break
                nodes = withContext(Dispatchers.IO) { TincCtl(netDir).nodes() }
                delay(pollDelayMillis(status.phase, anyPeer(nodes)) ?: break)
            }
        }
        LaunchedEffect(advanced, shown) {
            while (advanced && shown) {
                log = withContext(Dispatchers.IO) { DaemonLog(netDir).tail(200) }
                delay(2000)
            }
        }
        val state = remember(status, nodes, joined, refusal) { homeState(status, nodes) }
        if (!joined && joining) {
            BackHandler(!joinBusy) { joining = false }
            JoinScreen(
                joinLink, { joinLink = it; joinError = null }, joinBusy, joinError,
                onJoin = {
                    joinBusy = true
                    scope.launch {
                        joinError = withContext(Dispatchers.IO) {
                            runCatching { Join.run(this@MainActivity, netDir, joinLink) }
                                .exceptionOrNull()?.message
                        }
                        joinBusy = false
                        joined = joinError == null
                    }
                },
                onBack = { joining = false },
            )
            return
        }
        if (!joined) {
            OnboardingScreen(onScan = ::scanQr, onLink = { joining = true })
            return
        }
        if (advanced) {
            BackHandler { advanced = false }
            AdvancedScreen(log, onBack = { advanced = false })
            return
        }
        MainScreen(
            state, tab, onTab = { tab = it },
            // Stopping shows as off, so a tap then means on.
            onToggle = {
                if (status.phase == Phase.OFF || status.phase == Phase.STOPPING) prepareAndStart() else stop()
            },
            onHelpReport = { sendHelpReport(DaemonLog(netDir).tail(200)) },
            onSettings = { advanced = true },
            onVpnSettings = { startActivity(Intent(Settings.ACTION_VPN_SETTINGS)) },
        )
    }

    private fun anyPeer(nodes: Map<String, Boolean>): Boolean {
        val self = TincConf.name(netDir)
        return nodes.any { (name, online) -> online && name != self }
    }

    // Connected once any peer is reachable, so the ring does not turn
    // green on a daemon that is up but alone.
    private fun homeState(status: VpnStatus, nodes: Map<String, Boolean>): HomeState {
        val cfg = NetworkConfig.load(netDir)
        val self = cfg.name
        val devices = cfg.hosts.map { Device(it, "", online = nodes[it] == true, self = it == self) }
        val link = when (status.phase) {
            Phase.OFF, Phase.STOPPING -> Link.Off
            Phase.STARTING -> Link.Connecting
            Phase.ASLEEP -> Link.Sleeping
            Phase.ON -> if (anyPeer(nodes)) Link.Connected else Link.Connecting
        }
        return HomeState(
            network = cfg.network ?: "tincr",
            link = link,
            devices = devices,
            inviter = cfg.inviter ?: "the person who invited you",
            notice = when {
                status.lockdown -> Notice.Lockdown
                status.phase != Phase.OFF -> null
                else -> refusal ?: status.error?.let(Notice::stopped)
            },
        )
    }

    private fun scanQr() {
        scan.launch(
            ScanOptions().setDesiredBarcodeFormats(ScanOptions.QR_CODE)
                .setPrompt("Scan the invitation code").setBeepEnabled(false).setOrientationLocked(false),
        )
    }

    private fun sendHelpReport(log: String) {
        val send = Intent(Intent.ACTION_SEND).setType("text/plain")
            .putExtra(Intent.EXTRA_SUBJECT, "tincr help report")
            .putExtra(Intent.EXTRA_TEXT, log)
        startActivity(Intent.createChooser(send, "Send help report"))
    }

    private fun stop() = tell(TincrVpnService.ACTION_STOP)

    private fun tell(action: String) {
        startService(Intent(this, TincrVpnService::class.java).setAction(action))
    }

    private fun prepareAndStart() {
        refusal = null
        val ask = VpnService.prepare(this)
        if (ask != null) consent.launch(ask) else startVpn()
    }

    private fun startVpn() {
        try {
            startForegroundService(Intent(this, TincrVpnService::class.java))
        } catch (e: IllegalStateException) {
            refusal = Notice.stopped("Android did not let the VPN start: ${e.message}")
        }
    }
}

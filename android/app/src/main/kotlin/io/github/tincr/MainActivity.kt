package io.github.tincr

import android.Manifest
import android.content.Intent
import android.net.Uri
import android.net.VpnService
import android.os.Bundle
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts.RequestPermission
import androidx.activity.result.contract.ActivityResultContracts.StartActivityForResult
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import io.github.tincr.VpnCore.Phase
import io.github.tincr.ui.CameraDeniedDialog
import io.github.tincr.ui.HomeState
import io.github.tincr.ui.JoinScreen
import io.github.tincr.ui.JoinStep
import io.github.tincr.ui.Link
import io.github.tincr.ui.LogScreen
import io.github.tincr.ui.MainScreen
import io.github.tincr.ui.Notice
import io.github.tincr.ui.OnboardingScreen
import io.github.tincr.ui.ScanScreen
import io.github.tincr.ui.SettingsScreen
import io.github.tincr.ui.SettingsState
import io.github.tincr.ui.Tab
import io.github.tincr.ui.TincrTheme
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext

private const val LINK = "link"
private const val SCANNING = "scanning"

private enum class Page { MAIN, SETTINGS, LOG }

class MainActivity : ComponentActivity() {
    // Answered in onResume, which follows: until then the app may still
    // count as in the background, where a foreground service cannot start.
    private var consentAnswered = false
    private val consent = registerForActivityResult(StartActivityForResult()) { consentAnswered = true }

    // What kept the VPN from starting before the service ran.
    private var refusal by mutableStateOf<Notice?>(null)

    private val joiner by lazy { Joiner.get(this) }
    private var shown by mutableStateOf(false)

    // Here and not in App: a link from outside closes the scanner.
    private var scanning by mutableStateOf(false)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        setContent { TincrTheme { App() } }
        HostsJob.schedule(this)
        if (savedInstanceState == null) {
            handle(intent)
        } else {
            scanning = savedInstanceState.getBoolean(SCANNING)
            if (savedInstanceState.containsKey(LINK)) Joiner.restore(this, savedInstanceState.getString(LINK))
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        handle(intent)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBoolean(SCANNING, scanning)
        val join = joiner.state.value
        if (join.open) outState.putString(LINK, join.link.takeIf { join.step != JoinStep.JOINING })
    }

    private fun handle(intent: Intent) {
        // The list of recent apps sends the first intent once more.
        if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return
        intent.data?.takeIf { it.scheme == "tinc" }?.let {
            scanning = false
            joiner.open(it.toString())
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
        val join by joiner.state.collectAsState()
        var tab by rememberSaveable { mutableStateOf(Tab.Home) }
        // Joining or leaving a network starts over.
        var page by rememberSaveable(join.joined) { mutableStateOf(Page.MAIN) }
        val status by TincrVpnService.status.collectAsState()
        // Read again whenever a join or leaving ends. What we know about one
        // network says nothing about the next.
        val config = remember(join.joined, join.step) { NetworkConfig.load(networkDir) }
        var nodes by remember(config) { mutableStateOf(emptyMap<String, Boolean>()) }
        var subnets by remember(config) { mutableStateOf(emptyMap<String, List<String>>()) }
        var cameraDenied by rememberSaveable { mutableStateOf(false) }
        val camera = rememberLauncherForActivityResult(RequestPermission()) { granted ->
            if (granted) scanning = true else cameraDenied = true
        }
        // Every request makes tincd run, so ask only while someone looks
        // and the answer can change.
        LaunchedEffect(status.phase, shown, config) {
            if (status.phase != Phase.ON) nodes = emptyMap()
            while (shown) {
                if (status.phase != Phase.ON) break
                // Set out here: an answer that comes too late gets dropped.
                val (known, up) = withContext(Dispatchers.IO) {
                    TincCtl(networkDir).run { subnets() to nodes() }
                }
                subnets = known
                nodes = up
                delay(pollDelayMillis(status.phase, anyPeer(nodes)) ?: break)
            }
        }
        if (scanning) {
            var wrongCode by remember { mutableStateOf(false) }
            BackHandler { scanning = false }
            ScanScreen(
                wrongCode,
                onCode = {
                    wrongCode = Join.parseLink(it) == null
                    if (!wrongCode) {
                        scanning = false
                        joiner.open(it)
                    }
                },
                onLink = {
                    scanning = false
                    joiner.open()
                },
                onBack = { scanning = false },
            )
            return
        }
        if (cameraDenied) {
            CameraDeniedDialog(
                onSettings = {
                    cameraDenied = false
                    startActivity(
                        Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.fromParts("package", packageName, null)),
                    )
                },
                onLink = {
                    cameraDenied = false
                    joiner.open()
                },
                onDismiss = { cameraDenied = false },
            )
        }
        val scan = { camera.launch(Manifest.permission.CAMERA) }
        val network = config.network ?: "your network"
        if (join.open && join.step != JoinStep.LEAVING) {
            val back = { if (join.step == JoinStep.IDLE) joiner.close() else joiner.cancel() }
            BackHandler(onBack = back)
            JoinScreen(join, network.takeIf { join.joined }, joiner::edit, scan, { refusal = null; joiner.start() }, back)
            return
        }
        if (!join.joined) {
            OnboardingScreen(onScan = scan, onLink = { joiner.open() })
            return
        }
        // Nothing else to do until it is over.
        when (if (join.step == JoinStep.LEAVING) Page.SETTINGS else page) {
            Page.MAIN -> {
                BackHandler(tab != Tab.Home) { tab = Tab.Home }
                MainScreen(
                    remember(status, nodes, subnets, config, refusal) { homeState(config, network, status, nodes, subnets) },
                    tab, onTab = { tab = it },
                    // Stopping shows as off, so a tap then means on.
                    onToggle = {
                        if (status.phase == Phase.OFF || status.phase == Phase.STOPPING) prepareAndStart() else stop()
                    },
                    onHelpReport = { sendHelpReport(DaemonLog(networkDir).tail(200)) },
                    onSettings = { page = Page.SETTINGS },
                    onVpnSettings = { startActivity(Intent(Settings.ACTION_VPN_SETTINGS)) },
                )
            }
            Page.SETTINGS -> {
                BackHandler(join.step != JoinStep.LEAVING) { page = Page.MAIN }
                SettingsScreen(
                    SettingsState(
                        network, config.name.orEmpty(), config.addresses.map { it.address },
                        config.inviter ?: "unknown", version(),
                    ),
                    leaving = join.step == JoinStep.LEAVING, error = join.error,
                    onJoinOther = { joiner.open() }, onLog = { page = Page.LOG },
                    onLeave = { refusal = null; joiner.leave() }, onBack = { page = Page.MAIN },
                )
            }
            Page.LOG -> {
                var log by remember { mutableStateOf("") }
                LaunchedEffect(shown) {
                    while (shown) {
                        log = withContext(Dispatchers.IO) { DaemonLog(networkDir).tail(200) }
                        delay(2000)
                    }
                }
                BackHandler { page = Page.SETTINGS }
                LogScreen(log, onBack = { page = Page.SETTINGS })
            }
        }
    }

    private fun version() = packageManager.getPackageInfo(packageName, 0).versionName.orEmpty()

    private fun anyPeer(nodes: Map<String, Boolean>): Boolean {
        val self = TincConf.name(networkDir)
        return nodes.any { (name, online) -> online && name != self }
    }

    // Connected once any peer is reachable, so the ring does not turn
    // green on a daemon that is up but alone.
    private fun homeState(
        cfg: NetworkConfig,
        network: String,
        status: VpnStatus,
        nodes: Map<String, Boolean>,
        subnets: Map<String, List<String>>,
    ): HomeState {
        val link = when (status.phase) {
            Phase.OFF, Phase.STOPPING -> Link.Off
            Phase.STARTING -> Link.Connecting
            Phase.ASLEEP -> Link.Sleeping
            Phase.ON -> if (anyPeer(nodes)) Link.Connected else Link.Connecting
        }
        return HomeState(
            network = network,
            link = link,
            devices = devices(cfg, nodes, subnets),
            notice = when {
                status.lockdown -> Notice.Lockdown
                status.phase != Phase.OFF -> null
                else -> refusal ?: status.error?.let(Notice::stopped)
            },
        )
    }

    private fun sendHelpReport(log: String) {
        val send = Intent(Intent.ACTION_SEND).setType("text/plain")
            .putExtra(Intent.EXTRA_SUBJECT, "tincr help report")
            .putExtra(Intent.EXTRA_TEXT, log)
        startActivity(Intent.createChooser(send, "Share help report"))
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

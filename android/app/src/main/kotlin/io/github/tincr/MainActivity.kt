package io.github.tincr

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.net.VpnService
import android.os.Build
import android.os.Bundle
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts.OpenDocument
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
import androidx.lifecycle.compose.collectAsStateWithLifecycle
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
import io.github.tincr.ui.StatsScreen
import io.github.tincr.ui.StatsState
import io.github.tincr.ui.Tab
import io.github.tincr.ui.TincrTheme
import io.github.tincr.ui.link
import java.io.FileNotFoundException
import java.time.LocalDate
import java.time.ZoneId
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext

private const val LINK = "link"
private const val SCANNING = "scanning"
private const val UNREACHABLE_AFTER_MS = 15_000L

private enum class Page { MAIN, SETTINGS, STATS, LOG }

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
        // Someone waits for the network now.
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
        var page by rememberSaveable { mutableStateOf(Page.MAIN) }
        // Another network starts at home.
        LaunchedEffect(join.open) { if (join.open) page = Page.MAIN }
        val status by TincrVpnService.status.collectAsState()
        // Read again when the user comes back from the VPN settings.
        val lockdown = remember(shown) { isLockdown(this) }
        // Read again whenever a join or leaving ends. What we know about one
        // network says nothing about the next.
        val config = remember(join.joined, join.step) { NetworkConfig.load(networkDir) }
        var nodes by remember(config) { mutableStateOf(emptyMap<String, Boolean>()) }
        var subnets by remember(config) { mutableStateOf(emptyMap<String, List<String>>()) }
        fun anyPeer() = nodes.any { (name, online) -> online && name != config.name }
        val online by remember { online(this) }.collectAsStateWithLifecycle(true)
        val link = link(status.phase, online, anyPeer())
        var cameraDenied by rememberSaveable { mutableStateOf(false) }
        val camera = rememberLauncherForActivityResult(RequestPermission()) { granted ->
            if (granted) scanning = true else cameraDenied = true
        }
        val pickFile = rememberLauncherForActivityResult(OpenDocument()) { uri ->
            if (uri != null) {
                refusal = null
                joiner.import { contentResolver.openInputStream(uri) ?: throw FileNotFoundException("$uri") }
            }
        }
        // Asked once it is clear what for. After a "no" Android gives a rationale.
        val notify = rememberLauncherForActivityResult(RequestPermission()) {}
        LaunchedEffect(link) {
            if (link == Link.Connected && Build.VERSION.SDK_INT >= 33 &&
                !shouldShowRequestPermissionRationale(Manifest.permission.POST_NOTIFICATIONS)
            ) {
                notify.launch(Manifest.permission.POST_NOTIFICATIONS)
            }
        }
        // Every request makes tincd run, so ask only while someone looks
        // and the answer can change.
        LaunchedEffect(status.phase, shown, config, online) {
            if (status.phase != Phase.ON) nodes = emptyMap()
            // tincd takes a while to notice.
            else if (!online) nodes = (nodes.keys + config.hosts).associateWith { false }
            while (shown && online) {
                if (status.phase != Phase.ON) break
                // Set out here: an answer that comes too late gets dropped.
                val (known, up) = withContext(Dispatchers.IO) {
                    TincCtl(networkDir).run { subnets() to nodes() }
                }
                subnets = known
                nodes = up
                delay(pollDelayMillis(status.phase, anyPeer()) ?: break)
            }
        }
        var unreachable by remember(link, online) { mutableStateOf(false) }
        LaunchedEffect(link, online) {
            delay(UNREACHABLE_AFTER_MS)
            unreachable = link == Link.Connecting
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
        val network = config.network ?: getString(R.string.your_network)
        if (join.open && join.step != JoinStep.LEAVING) {
            val back = { if (join.step == JoinStep.IDLE) joiner.close() else joiner.cancel() }
            BackHandler(onBack = back)
            JoinScreen(
                join, network.takeIf { join.joined }, joiner::edit, scan,
                // Not every file app knows the type of a zip.
                onImport = { pickFile.launch(arrayOf("*/*")) },
                onJoin = { refusal = null; joiner.start() }, onBack = back,
            )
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
                val whyOff = (refusal ?: status.error?.let(Notice::stopped)).takeIf { status.phase == Phase.OFF }
                val notice = when {
                    whyOff != null -> whyOff
                    lockdown -> Notice.Lockdown
                    status.phase == Phase.OFF -> null
                    !online -> Notice.NoInternet
                    unreachable -> Notice.Unreachable
                    else -> null
                }
                val devices = remember(config, nodes, subnets) { devices(config, nodes, subnets) }
                MainScreen(
                    HomeState(network, link, devices, notice),
                    tab, onTab = { tab = it },
                    // Stopping shows as off, so a tap then means on.
                    onToggle = {
                        if (status.phase == Phase.OFF || status.phase == Phase.STOPPING) prepareAndStart() else stop()
                    },
                    onHelpReport = { sendHelpReport(refusal?.details ?: status.error) },
                    onSettings = { page = Page.SETTINGS },
                    onVpnSettings = { startActivity(Intent(Settings.ACTION_VPN_SETTINGS)) },
                )
            }
            Page.SETTINGS -> {
                BackHandler(join.step != JoinStep.LEAVING) { page = Page.MAIN }
                SettingsScreen(
                    SettingsState(
                        network, config.name.orEmpty(), config.addresses.map { it.address },
                        config.inviter ?: getString(R.string.unknown), version(),
                    ),
                    leaving = join.step == JoinStep.LEAVING, error = join.error,
                    onJoinOther = { joiner.open() }, onStats = { page = Page.STATS }, onLog = { page = Page.LOG },
                    onLeave = { refusal = null; joiner.leave() }, onBack = { page = Page.MAIN },
                )
            }
            Page.STATS -> {
                var stats by remember { mutableStateOf<StatsState?>(null) }
                val on = status.phase != Phase.OFF
                LaunchedEffect(shown, on) {
                    while (shown) {
                        stats = withContext(Dispatchers.IO) { readStats(config, on, subnets) }
                        delay(10_000)
                    }
                }
                BackHandler { page = Page.SETTINGS }
                stats?.let { StatsScreen(it, onShare = ::shareStats, onBack = { page = Page.SETTINGS }) }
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

    private fun sendHelpReport(error: String?) {
        val log = DaemonLog(networkDir).tail(200)
        val report = """
            tincr ${version()}, Android ${Build.VERSION.RELEASE}, ${Build.MANUFACTURER} ${Build.MODEL}
            VPN: ${TincrVpnService.status.value.phase}, ${error ?: "no error"}
        """.trimIndent() + "\n\n" + log
        val send = Intent(Intent.ACTION_SEND).setType("text/plain")
            .putExtra(Intent.EXTRA_SUBJECT, getString(R.string.report_subject))
            .putExtra(Intent.EXTRA_TEXT, report)
        startActivity(Intent.createChooser(send, getString(R.string.share_report)))
    }

    // `known`: what tincd says about each device, empty if it was not asked.
    private fun readStats(config: NetworkConfig, on: Boolean, known: Map<String, List<String>>): StatsState {
        val zone = ZoneId.systemDefault()
        val today = LocalDate.now(zone)
        fun List<Record>.since(day: LocalDate) = day.atStartOfDay(zone).toEpochSecond().let { start -> filter { it.at >= start } }
        val week = StatsFile(config.dir).read().splitAtMidnight(zone).since(today.minusDays(6))
        val owners = owners(config, known)
        val apps = week.map { it.app }.distinct().associateWith(::label)
        val causes = week.causes { apps[it.app] ?: owners[ipLiteral(it.cause)] ?: it.cause }
        val tip = causes.firstOrNull()?.first?.let {
            when {
                it.app.isEmpty() -> R.string.tip_device.takeIf { _ -> it.incoming }
                packageManager.getLaunchIntentForPackage(it.app) != null -> R.string.tip_app
                else -> null
            }
        }
        return StatsState(on, TincConf.onDemand(config.dir), week.awakePerDay(today, zone), causes, tip, week.since(today))
    }

    private fun label(app: String): String? = try {
        packageManager.getApplicationInfo(app, 0).loadLabel(packageManager).toString()
    } catch (_: PackageManager.NameNotFoundException) {
        null
    }

    private fun shareStats() {
        val send = Intent(Intent.ACTION_SEND).setType("text/plain")
            .putExtra(Intent.EXTRA_SUBJECT, "tincr ${version()}, ${Build.MODEL}")
            .putExtra(Intent.EXTRA_TEXT, StatsFile(networkDir).export())
        startActivity(Intent.createChooser(send, getString(R.string.share_stats)))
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

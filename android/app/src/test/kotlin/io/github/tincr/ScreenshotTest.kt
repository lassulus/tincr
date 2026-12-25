package io.github.tincr

import androidx.compose.runtime.Composable
import androidx.compose.ui.test.isDialog
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.onRoot
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollTo
import com.github.takahirom.roborazzi.captureRoboImage
import io.github.tincr.ui.CameraDeniedDialog
import io.github.tincr.ui.Device
import io.github.tincr.ui.HomeState
import io.github.tincr.ui.JoinError
import io.github.tincr.ui.JoinScreen
import io.github.tincr.ui.JoinState
import io.github.tincr.ui.JoinStep
import io.github.tincr.ui.LeaveDialog
import io.github.tincr.ui.Link
import io.github.tincr.ui.LogScreen
import io.github.tincr.ui.MainScreen
import io.github.tincr.ui.Notice
import io.github.tincr.ui.OnboardingScreen
import io.github.tincr.ui.SettingsScreen
import io.github.tincr.ui.SettingsState
import io.github.tincr.ui.StatsScreen
import io.github.tincr.ui.StatsState
import io.github.tincr.ui.Tab
import io.github.tincr.ui.TincrTheme
import java.time.LocalDate
import org.junit.Rule
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import org.robolectric.annotation.GraphicsMode

// `gradle recordRoborazziDebug` renders every screen state to
// build/outputs/roborazzi/*.png. There are no goldens to diff against.
// The test proves each state composes, and the PNGs are for review.
@RunWith(RobolectricTestRunner::class)
@GraphicsMode(GraphicsMode.Mode.NATIVE)
@Config(sdk = [35], qualifiers = "w393dp-h852dp-xxhdpi")
class ScreenshotTest {
    @get:Rule
    val compose = createComposeRule()

    private val family = HomeState(
        network = "Family network",
        link = Link.Connected,
        devices = listOf(
            Device("Jörg’s server", "10.20.0.1", online = true),
            Device("Mama’s phone", "10.20.0.7", online = true, self = true),
            Device("Papa’s laptop", "10.20.0.9", online = false),
            Device("Living room TV", null, online = true),
        ),
    )

    private fun shot(name: String, dialog: Boolean = false, content: @Composable () -> Unit) {
        compose.setContent { TincrTheme { content() } }
        // A dialog is a root of its own.
        val root = if (dialog) compose.onNode(isDialog()) else compose.onRoot()
        root.captureRoboImage("build/outputs/roborazzi/$name.png")
    }

    @Composable
    private fun main(state: HomeState, tab: Tab) =
        MainScreen(state, tab, onTab = {}, onToggle = {}, onHelpReport = {}, onSettings = {}, onVpnSettings = {})

    @Test fun onboarding() = shot("1_onboarding") { OnboardingScreen({}, {}) }
    private val join = JoinState(open = true, link = "tinc://join/example.org/" + "x".repeat(48))

    private fun joinShot(name: String, state: JoinState, current: String? = null) = shot(name) { JoinScreen(state, current, {}, {}, {}, {}, {}) }

    @Test fun joinIdle() = joinShot("1_join", join)
    @Test fun joinEmpty() = joinShot("1_join_empty", JoinState(open = true))
    @Test fun joinError() {
        val details = "Connecting to example.org port 655...\nCould not connect to 192.0.2.1:655: Connection refused (os error 111)"
        joinShot("1_join_error", join.copy(error = JoinError(R.string.join_unreachable, details)))
        compose.onNodeWithText("Details").performClick()
        compose.onRoot().captureRoboImage("build/outputs/roborazzi/1_join_error_details.png")
    }
    @Test fun joining() = joinShot("1_joining", join.copy(step = JoinStep.JOINING))
    @Test fun cameraDenied() = shot("1_camera_denied", dialog = true) { CameraDeniedDialog({}, {}, {}) }
    @Test fun joinOther() = joinShot("1_join_other", join, "Family network")
    @Test fun leave() = shot("5_leave", dialog = true) { LeaveDialog("Family network", {}, {}) }
    @Test fun settings() = shot("5_settings") {
        val state = SettingsState("Family network", "mamas_phone", listOf("10.20.0.7", "fd00::7"), "server", "0.1.0")
        SettingsScreen(state, false, null, {}, {}, {}, {}, {})
    }

    private val wake = Record(Record.Kind.WAKE, 0, "cell", true, 380)
    private val stats = StatsState(
        on = true, sleeps = true,
        days = listOf(900L, 1500L, 0L, 11_400L, 600L, 1200L, 760L)
            .mapIndexed { i, seconds -> LocalDate.of(2026, 3, 2).plusDays(i.toLong()) to seconds },
        causes = listOf("Browser" to 10_440L, "server" to 3_120L).map { (name, seconds) -> Cause(name, seconds, wake) },
        tip = R.string.tip_app,
        today = listOf(wake, wake.copy(screenOn = false), wake.copy(kind = Record.Kind.CHECK)),
    )

    @Test fun statistics() = shot("5_stats") { StatsScreen(stats, {}, {}) }

    @Test fun statisticsNone() = shot("5_stats_none") { StatsScreen(StatsState(on = true, sleeps = true), {}, {}) }

    @Test fun statisticsDetails() {
        shot("5_stats_details") { StatsScreen(stats, {}, {}) }
        compose.onNodeWithText("Details and sharing").performScrollTo().performClick()
        compose.onNodeWithText("Share statistics").performScrollTo()
        compose.onRoot().captureRoboImage("build/outputs/roborazzi/5_stats_details.png")
    }

    @Config(qualifiers = "+de")
    @Test fun statisticsGerman() = shot("9_de_stats") { StatsScreen(stats, {}, {}) }

    @Config(fontScale = 2f)
    @Test fun statisticsLargeFont() = shot("8_font_stats") { StatsScreen(stats, {}, {}) }
    @Test fun homeConnected() = shot("2_home_connected") { main(family, Tab.Home) }
    @Test fun homeOff() = shot("2_home_off") { main(family.copy(link = Link.Off), Tab.Home) }
    @Test fun homeConnecting() = shot("2_home_connecting") { main(family.copy(link = Link.Connecting), Tab.Home) }
    @Test fun homeSleeping() = shot("2_home_sleeping") {
        main(family.copy(link = Link.Sleeping, devices = family.devices.map { it.copy(online = null) }), Tab.Home)
    }
    @Test fun devices() = shot("3_devices") { main(family, Tab.Devices) }
    private val offline = family.copy(
        link = Link.Connecting, devices = family.devices.map { it.copy(online = false) }, notice = Notice.NoInternet,
    )
    @Test fun homeNoInternet() = shot("2_home_no_internet") { main(offline, Tab.Home) }
    @Test fun devicesNoInternet() =
        shot("3_devices_no_internet") { main(offline, Tab.Devices) }
    @Test fun homeUnreachable() =
        shot("2_home_unreachable") { main(family.copy(link = Link.Connecting, notice = Notice.Unreachable), Tab.Home) }
    @Test fun homeLockdown() = shot("2_home_lockdown") { main(family.copy(notice = Notice.Lockdown), Tab.Home) }
    private val denied = family.copy(link = Link.Off, notice = Notice.Denied)
    @Test fun homeDenied() = shot("2_home_denied") { main(denied, Tab.Home) }
    @Test fun homeStopped() = shot("2_home_stopped") {
        val notice = Notice.stopped("tincd exited (1): [ERROR tincd] Can't bind to 0.0.0.0 port 655")
        main(family.copy(link = Link.Off, notice = notice), Tab.Home)
    }
    @Test fun help() = shot("4_help") { main(family, Tab.Help) }
    @Test fun log() = shot("5_log") {
        LogScreen("tincd 0.1.0 starting\nListening on 0.0.0.0 port 12655\nConnected to gate", onBack = {})
    }

    @Config(qualifiers = "+night")
    @Test fun homeDark() = shot("6_dark_home") { main(family.copy(notice = Notice.Lockdown), Tab.Home) }

    @Config(qualifiers = "+night")
    @Test fun joinDark() = joinShot("6_dark_join", join.copy(error = JoinError(R.string.join_refused, "x")))

    @Config(qualifiers = "w852dp-h393dp-land")
    @Test fun homeLandscape() = shot("7_land_home") { main(family.copy(notice = Notice.Lockdown), Tab.Home) }

    @Config(qualifiers = "w852dp-h393dp-land")
    @Test fun onboardingLandscape() = shot("7_land_onboarding") { OnboardingScreen({}, {}) }

    @Config(qualifiers = "w393dp-h400dp")
    @Test fun homeSplitScreen() = shot("7_split_home") { main(family, Tab.Home) }

    @Config(qualifiers = "+de")
    @Test fun homeGerman() = shot("9_de_home") { main(denied, Tab.Home) }

    @Config(qualifiers = "+fr")
    @Test fun homeFrench() = shot("9_fr_home") { main(denied, Tab.Home) }

    @Config(qualifiers = "+es")
    @Test fun homeSpanish() = shot("9_es_home") { main(denied, Tab.Home) }

    @Config(qualifiers = "+it")
    @Test fun homeItalian() = shot("9_it_home") { main(denied, Tab.Home) }

    @Config(qualifiers = "+nl")
    @Test fun homeDutch() = shot("9_nl_home") { main(denied, Tab.Home) }

    @Config(fontScale = 2f)
    @Test fun onboardingLargeFont() = shot("8_font_onboarding") { OnboardingScreen({}, {}) }

    @Config(fontScale = 2f)
    @Test fun homeLargeFont() = shot("8_font_home") { main(family, Tab.Home) }

    @Config(fontScale = 2f)
    @Test fun devicesLargeFont() = shot("8_font_devices") { main(family, Tab.Devices) }
}

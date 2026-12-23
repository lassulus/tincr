package io.github.tincr.ui

import androidx.annotation.StringRes
import io.github.tincr.Cause
import io.github.tincr.R
import io.github.tincr.Record
import io.github.tincr.VpnCore
import io.github.tincr.VpnCore.Phase
import java.time.LocalDate

// Sleeping: tincd is idle and wakes with the first packet for the network.
enum class Link { Connected, Connecting, Sleeping, Off }

// Connected once any peer is reachable, so the ring does not turn green on a
// daemon that is up but alone. `online`: whether the phone is.
fun link(phase: Phase, online: Boolean, anyPeer: Boolean) = when (phase) {
    Phase.OFF, Phase.STOPPING -> Link.Off
    Phase.STARTING -> Link.Connecting
    Phase.ASLEEP -> if (online) Link.Sleeping else Link.Connecting
    Phase.ON -> if (online && anyPeer) Link.Connected else Link.Connecting
}

// Degraded states are phrased as instructions, never diagnoses.
// `vpnSettings`: only Android's VPN settings can fix it. `details` is for
// whoever helps, in English.
data class Notice(
    @StringRes val title: Int,
    @StringRes val body: Int,
    val vpnSettings: Boolean = false,
    val details: String = "",
) {
    companion object {
        val NoInternet = Notice(R.string.no_internet, R.string.no_internet_hint)
        val Unreachable = Notice(R.string.unreachable, R.string.unreachable_hint)

        // Always-on VPN with "Block connections without VPN". The app
        // only routes the mesh, so on or off there is no internet.
        val Lockdown = Notice(R.string.lockdown, R.string.lockdown_hint, vpnSettings = true)

        // Android answers the consent request with a refusal, without
        // asking, while another app is the Always-on VPN.
        val Denied = Notice(
            R.string.denied, R.string.denied_hint, vpnSettings = true, details = "The VPN permission was not granted.",
        )

        // Android reports both cases the same way.
        private val Revoked = Notice(R.string.revoked, R.string.revoked_hint, details = VpnCore.REVOKED)

        fun stopped(reason: String) =
            if (reason == VpnCore.REVOKED) Revoked
            else Notice(R.string.stopped, R.string.stopped_hint, details = reason)
    }
}

enum class JoinStep { IDLE, JOINING, LEAVING }

// `open`: the join screen is there, also to change from one network to another.
data class JoinState(
    val joined: Boolean = false,
    val open: Boolean = false,
    val link: String = "",
    val step: JoinStep = JoinStep.IDLE,
    val error: JoinError? = null,
)

// `details` is for whoever helps, in English. Usually what tinc printed.
class JoinError(@StringRes val text: Int, val details: String) : Exception(details)

data class Device(
    val name: String,
    val address: String?,
    // Null if nobody knows, asleep for example.
    val online: Boolean?,
    val self: Boolean = false,
)

data class HomeState(
    val network: String,
    val link: Link,
    val devices: List<Device>,
    val notice: Notice? = null,
) {
    val onlineCount get() = devices.count { it.online == true }
}

// `sleeps`: tincd runs with OnDemand. `days`: seconds awake, today last.
data class StatsState(
    val on: Boolean,
    val sleeps: Boolean,
    val days: List<Pair<LocalDate, Long>> = emptyList(),
    val causes: List<Cause> = emptyList(),
    // For the longest cause, if the user can do something about it.
    @StringRes val tip: Int? = null,
    val today: List<Record> = emptyList(),
)

data class SettingsState(
    val network: String,
    val device: String,
    val addresses: List<String>,
    val inviter: String,
    val version: String,
)

package io.github.tincr.ui

import io.github.tincr.VpnCore
import io.github.tincr.VpnCore.Phase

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
// whoever helps.
data class Notice(
    val title: String,
    val body: String,
    val vpnSettings: Boolean = false,
    val details: String = "",
) {
    companion object {
        val NoInternet = Notice(
            "No internet connection",
            "The network will reconnect by itself when you’re back online.",
        )
        val Unreachable = Notice(
            "No device can be reached",
            "They may be switched off, or your internet connection does not let tincr through.",
        )

        // Always-on VPN with "Block connections without VPN". The app
        // only routes the mesh, so on or off there is no internet.
        val Lockdown = Notice(
            "Android blocks the internet",
            "Open the VPN settings and turn off “Block connections without VPN”.",
            vpnSettings = true,
        )

        // Android answers the consent request with a refusal, without
        // asking, while another app is the Always-on VPN.
        val Denied = Notice(
            "Android did not allow the VPN",
            "tincr needs this permission. Tap the button again and choose OK. " +
                "If you were not asked, another app is set as Always-on VPN. Turn that off in the VPN settings.",
            vpnSettings = true,
        )

        // Android reports both cases the same way.
        private val Revoked = Notice(
            "The VPN was turned off",
            "Either in Android’s settings or because another VPN app took over. Tap the button to turn it on again.",
            details = VpnCore.REVOKED,
        )

        fun stopped(reason: String) = if (reason == VpnCore.REVOKED) Revoked else Notice(
            "The VPN turned itself off",
            "Tap the button to try again. If it keeps happening, share a help report.",
            details = reason,
        )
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

// `details` is for whoever helps, usually what tinc printed.
class JoinError(val text: String, val details: String) : Exception(text) {
    companion object {
        const val INCOMPLETE = "This is not a complete invitation link. Copy the whole link again."
        const val REFUSED = "Joining didn’t work. Try again. If it fails again, " +
            "the invitation was probably used already or has expired. Ask for a new one."
        const val UNREACHABLE = "Can’t reach the other computer. Check your internet connection, " +
            "or ask whether it is switched on. Your invitation still works."
        const val OFFLINE = "You’re offline. Connect to the internet and try again."
        const val NO_ADDRESS = "This invitation has no address for this device. " +
            "Ask for a new one and show them this message."
        const val UNUSABLE = "This invitation can’t work on this device. " +
            "Ask for a new one and show them this message."
        const val NOT_LEFT = "Leaving didn’t work. Try again, or restart the phone first."
        const val FAILED = "Joining didn’t work. Try again. If it fails again, ask for a new invitation."
    }
}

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

data class SettingsState(
    val network: String,
    val device: String,
    val addresses: List<String>,
    val inviter: String,
    val version: String,
)

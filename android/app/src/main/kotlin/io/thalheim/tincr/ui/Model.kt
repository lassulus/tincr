package io.thalheim.tincr.ui

// Sleeping: tincd is idle and wakes with the first packet for the network.
enum class Link { Connected, Connecting, Sleeping, Off }

// Degraded states are phrased as instructions, never diagnoses.
// `vpnSettings`: only Android's VPN settings can fix it.
data class Notice(val title: String, val body: String, val vpnSettings: Boolean = false) {
    companion object {
        val NoInternet = Notice(
            "No internet connection",
            "The network will reconnect by itself when you’re back online.",
        )
        val NewPhone = Notice(
            "This looks like a new phone",
            "Ask the person who invited you for a fresh invitation.",
        )

        // Always-on VPN with "Block connections without VPN". The app
        // only routes the mesh, so Android drops everything else.
        val Lockdown = Notice(
            "The rest of the internet is blocked",
            "Open the VPN settings and turn off “Block connections without VPN”.",
            vpnSettings = true,
        )

        // Android answers the consent request with a refusal, without
        // asking, while another app is the Always-on VPN.
        val Denied = Notice(
            "Android did not allow the VPN",
            "If you were not asked, another app is set as Always-on VPN. " +
                "Turn that off in the VPN settings, then try again.",
            vpnSettings = true,
        )

        fun stopped(reason: String) = Notice("The VPN turned itself off", reason)
    }
}

data class Device(
    val name: String,
    val role: String,
    val online: Boolean,
    val self: Boolean = false,
)

data class HomeState(
    val network: String,
    val link: Link,
    val devices: List<Device>,
    val inviter: String,
    val notice: Notice? = null,
) {
    val onlineCount get() = devices.count { it.online }
}

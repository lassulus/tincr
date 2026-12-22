package io.github.tincr

import android.content.Context
import android.net.VpnService
import android.provider.Settings

// Whether we are the Always-on VPN with "Block connections without VPN".
// VpnService.isLockdownEnabled is false while the VPN is off, and that is
// when nothing at all gets through. The setting is not in the SDK, but
// Android marks it as readable for apps.
fun isLockdown(context: Context): Boolean = try {
    // The setting may be another app's. Android then refuses to prepare us.
    Settings.Secure.getInt(context.contentResolver, "always_on_vpn_lockdown", 0) != 0 &&
        VpnService.prepare(context) == null
} catch (_: SecurityException) {
    false
}

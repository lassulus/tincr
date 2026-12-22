package io.github.tincr

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.net.VpnService
import android.util.Log

// An app update and a reboot end the VPN. Brings back one that was on.
// Android lets an app start a foreground service from both broadcasts.
class RestartReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (!TincrVpnService.wanted(context)) return
        // Without consent the service may not go to the foreground, and
        // Android kills the app for that.
        if (VpnService.prepare(context) != null) return
        try {
            context.startForegroundService(Intent(context, TincrVpnService::class.java))
        } catch (e: IllegalStateException) {
            Log.w("tincr", "no restart after ${intent.action}", e)
        }
    }
}

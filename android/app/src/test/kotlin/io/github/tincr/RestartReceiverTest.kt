package io.github.tincr

import android.content.Intent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowVpnService

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class RestartReceiverTest {
    private val app = RuntimeEnvironment.getApplication()

    private fun started(): String? {
        RestartReceiver().onReceive(app, Intent(Intent.ACTION_MY_PACKAGE_REPLACED))
        return shadowOf(app).nextStartedService?.component?.className
    }

    @Test
    fun bringsBackOnlyAWantedVpnWithConsent() {
        ShadowVpnService.setPrepareResult(null)
        assertNull(started())
        TincrVpnService.remember(app, true)
        assertEquals(TincrVpnService::class.java.name, started())
        // Android kills an app that starts a foreground service and may not.
        ShadowVpnService.setPrepareResult(Intent())
        assertNull(started())
    }
}

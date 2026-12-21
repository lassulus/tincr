package io.thalheim.tincr

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class DoorbellTest {
    @Test
    fun alarmIsNeverSoonerThanDozeAllows() {
        assertEquals(540_000L, Doorbell.alarmDelayMillis(180))
        assertEquals(2_520_000L, Doorbell.alarmDelayMillis(2520))
        // Awake or searching: ask again later.
        assertEquals(540_000L, Doorbell.alarmDelayMillis(0))
        // tincd did not answer: it may be restarting.
        assertEquals(540_000L, Doorbell.alarmDelayMillis(null))
        // Not OnDemand: no doorbell to check, no alarm.
        assertNull(Doorbell.alarmDelayMillis(-1))
    }

    @Test
    fun linesThatMoveTheWakeLock() {
        val wake = "[INFO  tincd::ondemand] Waking up: WAKE from hub"
        val sleep = "[INFO  tincd::ondemand] No traffic for 300 seconds, going to sleep"
        assertEquals(Doorbell.Event.WAKE, Doorbell.event(wake))
        assertEquals(Doorbell.Event.SLEEP, Doorbell.event(sleep))
        val parked = "[INFO  tincd::ondemand] hub holds our doorbell"
        assertEquals(Doorbell.Event.PARKED, Doorbell.event(parked))
        val none = "[INFO  tincd::ondemand] No doorbell, trying again in 5 s"
        assertEquals(Doorbell.Event.NO_DOORBELL, Doorbell.event(none))
        val never = "[INFO  tincd::ondemand] No doorbell: no ConnectTo peer holds one"
        assertEquals(Doorbell.Event.NO_DOORBELL, Doorbell.event(never))
        assertEquals(Doorbell.Event.READY, Doorbell.event("[INFO  tincd] Ready"))
        val asking = "[INFO  tincd::ondemand] Asking hub to hold our doorbell, keepalive 540 s"
        assertEquals(Doorbell.Event.ASKING, Doorbell.event(asking))
        assertNull(Doorbell.event("[INFO  tincd::ondemand] Left the doorbell at hub"))
    }

    @Test
    fun networkIdHasNoSpaces() {
        assertEquals("wifi", Doorbell.networkId(wifi = true, cellular = false, operator = null))
        assertEquals("cell:26201", Doorbell.networkId(wifi = false, cellular = true, operator = "262 01"))
        assertEquals("cell:", Doorbell.networkId(wifi = false, cellular = true, operator = null))
        assertEquals("other", Doorbell.networkId(wifi = false, cellular = false, operator = "x"))
    }
}

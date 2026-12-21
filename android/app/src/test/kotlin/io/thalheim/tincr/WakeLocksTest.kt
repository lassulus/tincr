package io.thalheim.tincr

import io.thalheim.tincr.WakeLocks.Purpose
import org.junit.Assert.assertEquals
import org.junit.Test

class WakeLocksTest {
    @Test
    fun parkingDoesNotCutAnotherExchange() {
        val locks = WakeLocks()
        assertEquals(25_000L, locks.hold(Purpose.EXCHANGE, 25_000, now = 0))
        assertEquals(25_000L, locks.hold(Purpose.NETWORK, 25_000, now = 1_000))
        // The first exchange parked. The doorbell still moves.
        assertEquals(24_000L, locks.release(Purpose.EXCHANGE, now = 2_000))
    }

    @Test
    fun shorterHoldDoesNotShortenTheLock() {
        val locks = WakeLocks()
        locks.hold(Purpose.EXCHANGE, 25_000, now = 0)
        assertEquals(24_000L, locks.hold(Purpose.CHECK, 10_000, now = 1_000))
        assertEquals(9_000L, locks.release(Purpose.EXCHANGE, now = 2_000))
    }

    @Test
    fun nothingLeftReleases() {
        val locks = WakeLocks()
        locks.hold(Purpose.EXCHANGE, 25_000, now = 0)
        assertEquals(0L, locks.release(Purpose.EXCHANGE, now = 1_000))
        locks.hold(Purpose.CHECK, 10_000, now = 0)
        assertEquals(0L, locks.release(Purpose.NETWORK, now = 10_000))
    }
}

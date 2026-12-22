package io.github.tincr

import io.github.tincr.VpnCore.Action
import io.github.tincr.VpnCore.Event
import io.github.tincr.VpnCore.Network
import io.github.tincr.VpnCore.Phase
import io.github.tincr.WakeLocks.Purpose
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class VpnCoreTest {
    private val ready = Event.Line("[INFO  tincd] Ready")
    private val parked = Event.Line("[INFO  tincd::ondemand] hub holds our doorbell")
    private val wake = Event.Line("[INFO  tincd::ondemand] Waking up: WAKE from hub")
    private val wifi = Network(1, "wifi", validated = true)
    private val dns = listOf("192.168.1.1")
    private val off = listOf(
        Action.Publish(Phase.STOPPING),
        Action.Remember(false),
        Action.Shutdown,
        Action.Publish(Phase.OFF),
        Action.Finish,
    )

    private fun VpnCore.run(vararg events: Event, now: Long = 0) =
        events.map { step(it, now) }.last()

    private fun running() = VpnCore(enabled = false).apply { run(Event.Start, ready) }

    @Test
    fun uiPollsOnlyWhileTheAnswerCanChange() {
        assertEquals(1_000L, pollDelayMillis(Phase.ON, connected = false))
        assertEquals(15_000L, pollDelayMillis(Phase.ON, connected = true))
        for (phase in Phase.entries - Phase.ON) {
            assertEquals(null, pollDelayMillis(phase, connected = true))
        }
    }

    @Test
    fun startLaunchesAndRemembers() {
        assertEquals(
            listOf(Action.Remember(true), Action.Publish(Phase.STARTING), Action.Launch),
            VpnCore(enabled = false).step(Event.Start, 0),
        )
    }

    @Test
    fun stopWhileStartingTakesTheWayOff() {
        val core = VpnCore(enabled = false)
        core.step(Event.Start, 0)
        assertEquals(off, core.step(Event.Stop, 0))
        // What the cancelled start still reports changes nothing.
        assertEquals(emptyList<Action>(), core.step(ready, 0))
        assertEquals(emptyList<Action>(), core.step(Event.Underlay(wifi), 0))
    }

    @Test
    fun everyCauseEndsTheSameWay() {
        val revoked = running().step(Event.Revoked, 0)
        assertEquals(off.map { it::class }, revoked.map { it::class })
        assertTrue(Action.Publish(Phase.OFF, "Android took the VPN permission away.") in revoked)
        val failed = VpnCore(enabled = false).run(Event.Start, Event.Failed("no tun"))
        assertTrue(Action.Publish(Phase.OFF, "no tun") in failed)
        assertEquals(off.map { it::class }, failed.map { it::class })
    }

    @Test
    fun newProcessBringsBackOnlyAnEnabledVpn() {
        val launch = listOf(Action.Publish(Phase.STARTING), Action.Launch)
        // The service took the lock for a check. There is none to do.
        val unlock = Action.Release(Purpose.CHECK)
        assertEquals(launch, VpnCore(enabled = true).step(Event.Resume, 0))
        // The alarm of the dead process fires before Android restarts us.
        assertEquals(listOf(unlock) + launch, VpnCore(enabled = true).step(Event.Alarm, 0))
        assertEquals(listOf(Action.Finish), VpnCore(enabled = false).step(Event.Resume, 0))
        assertEquals(listOf(unlock, Action.Finish), VpnCore(enabled = false).step(Event.Alarm, 0))
    }

    @Test
    fun refreshPublishesButNeverStarts() {
        assertEquals(listOf(Action.Publish(Phase.ON)), running().step(Event.Refresh, 0))
        assertEquals(listOf(Action.Finish), VpnCore(enabled = true).step(Event.Refresh, 0))
    }

    @Test
    fun staleAlarmDoesNotDisturbAStart() {
        val core = VpnCore(enabled = true)
        core.step(Event.Resume, 0)
        assertEquals(listOf(Action.Release(Purpose.CHECK)), core.step(Event.Alarm, 0))
        assertTrue(Action.Keepalive in core.step(ready, 0))
    }

    @Test
    fun networkSeenBeforeTincdIsReadyIsReportedThen() {
        val core = VpnCore(enabled = false)
        core.run(Event.Start, Event.Underlay(wifi, dns))
        assertEquals(
            listOf(
                Action.Publish(Phase.ON),
                Action.Report("wifi"),
                Action.Forward(dns),
                Action.Keepalive,
            ),
            core.step(ready, 0),
        )
        // Signal strength and the like.
        assertEquals(emptyList<Action>(), core.step(Event.Underlay(wifi, dns), 0))
    }

    @Test
    fun networkKnownAtLaunchIsNotReported() {
        val core = VpnCore(enabled = false)
        core.run(Event.Start, Event.Underlay(wifi), Event.Launched)
        assertFalse(core.step(ready, 0).any { it is Action.Report })
        val lte = Network(2, "lte", validated = true)
        assertTrue(Action.Report("lte") in core.step(Event.Underlay(lte), 0))
    }

    @Test
    fun unsentUpdatesAreSentAgain() {
        val core = running()
        core.step(Event.Underlay(wifi, dns), 0)
        assertEquals(
            listOf(Action.SyncLater(VpnCore.RETRY_MS)),
            core.step(Event.Unsent(Action.Forward(dns)), 0),
        )
        assertEquals(listOf(Action.Forward(dns)), core.step(Event.SyncDue, 0))
        assertEquals(emptyList<Action>(), core.step(Event.SyncDue, 0))
        // Asleep the alarm does it, a hung tincd must not keep the CPU on.
        core.step(parked, 0)
        assertEquals(
            listOf(Action.SetAlarm(540_000)),
            core.step(Event.Unsent(Action.Report("wifi")), 0),
        )
        assertTrue(Action.Report("wifi") in core.step(Event.Alarm, 0))
    }

    @Test
    fun lossIsReportedWithAnEmptyId() {
        val core = running()
        core.step(Event.Underlay(wifi), 0)
        assertTrue(Action.Report("") in core.step(Event.Underlay(null), 0))
        val portal = wifi.copy(validated = false)
        assertTrue(Action.Report("wifi") in core.step(Event.Underlay(portal), 0))
        // The captive portal let us through: tincd may leave its backoff.
        assertTrue(Action.Report("wifi") in core.step(Event.Underlay(wifi), 0))
    }

    @Test
    fun resolversFollowTheNetwork() {
        val core = VpnCore(enabled = false)
        core.step(Event.Start, 0)
        // Also an empty list: tincd may have one from its config.
        assertTrue(Action.Forward(emptyList()) in core.step(ready, 0))
        core.step(Event.Underlay(wifi, dns), 0)
        // Same network, new resolvers: no retry.
        val other = listOf("192.168.1.2")
        assertEquals(listOf(Action.Forward(other)), core.step(Event.Underlay(wifi, other), 0))
    }

    @Test
    fun alarmFollowsASleepingTincd() {
        val core = running()
        // An OnDemand tincd starts asleep and parks without a word before.
        assertEquals(
            listOf(Action.Publish(Phase.ASLEEP), Action.Keepalive, Action.Release(Purpose.EXCHANGE)),
            core.step(parked, 0),
        )
        assertEquals(listOf(Action.Keepalive), core.step(Event.Alarm, 0))
        // Its PING is out: the lock of the check stays.
        assertEquals(listOf(Action.SetAlarm(2_520_000)), core.step(Event.Answer(2520), 0))
        // Parked anew, perhaps with another interval.
        assertEquals(
            listOf(Action.Keepalive, Action.Release(Purpose.EXCHANGE)),
            core.step(parked, 0),
        )
        // No answer: nothing to wait for, but ask again.
        assertEquals(
            listOf(Action.Release(Purpose.CHECK), Action.SetAlarm(540_000)),
            core.step(Event.Answer(null), 0),
        )
    }

    @Test
    fun awakeTincdNeedsNeitherLockNorAlarm() {
        val core = running()
        val unlock = listOf(Action.Release(Purpose.CHECK))
        assertEquals(unlock, core.step(Event.Answer(0), 0))
        assertEquals(unlock, core.step(Event.Answer(-1), 0))
        assertEquals(listOf(Action.Report("wifi")), core.step(Event.Underlay(wifi), 0))
        core.step(parked, 0)
        core.step(wake, 0)
        assertEquals(unlock, core.step(Event.Answer(0), 0))
        assertEquals(listOf(Action.Report("")), core.step(Event.Underlay(null), 0))
    }

    @Test
    fun networkLockEndsWhenTheDoorbellHasMoved() {
        val core = running()
        core.step(parked, 0)
        val hold = Action.Hold(Purpose.NETWORK, Doorbell.EXCHANGE_LOCK_MS)
        assertEquals(listOf(hold, Action.Report("wifi")), core.step(Event.Underlay(wifi), 0))
        // Still the line of an earlier exchange.
        assertFalse(Action.Release(Purpose.NETWORK) in core.step(parked, 0))
        core.step(Event.Line("[INFO  tincd::ondemand] Asking hub to hold our doorbell, keepalive 540 s"), 0)
        assertTrue(Action.Release(Purpose.NETWORK) in core.step(parked, 0))
        assertFalse(Action.Release(Purpose.NETWORK) in core.step(parked, 0))
        // No relay on the new network either.
        core.step(Event.Underlay(null), 0)
        val none = Event.Line("[INFO  tincd::ondemand] No doorbell, trying again in 5 s")
        assertTrue(Action.Release(Purpose.NETWORK) in core.step(none, 0))
    }

    @Test
    fun sleepAndWakeShowAndHoldTheCpu() {
        val core = running()
        val hold = Action.Hold(Purpose.EXCHANGE, Doorbell.EXCHANGE_LOCK_MS)
        assertEquals(
            listOf(hold, Action.Publish(Phase.ASLEEP)),
            core.step(Event.Line("[INFO  tincd::ondemand] No traffic for 300 seconds, going to sleep"), 0),
        )
        assertEquals(listOf(hold, Action.Publish(Phase.ON)), core.step(wake, 0))
    }

    @Test
    fun tincdThatDiesYoungTurnsTheVpnOff() {
        val core = running()
        core.step(Event.Line("[ERROR tincd] out of luck"), 0)
        val out = core.step(Event.Exited(1), VpnCore.RESTART_AFTER_MS - 1)
        assertEquals(off.map { it::class }, out.map { it::class })
        assertTrue(Action.Publish(Phase.OFF, "tincd exited (1): [ERROR tincd] out of luck") in out)
    }

    @Test
    fun tincdThatRanForAWhileIsStartedAgain() {
        val core = running()
        core.step(Event.Underlay(wifi), 0)
        assertEquals(
            listOf(Action.Shutdown, Action.Publish(Phase.STARTING), Action.Launch),
            core.step(Event.Exited(1), VpnCore.RESTART_AFTER_MS),
        )
        // The new tincd has not heard of the network.
        assertTrue(Action.Report("wifi") in core.step(ready, VpnCore.RESTART_AFTER_MS))
    }

    @Test
    fun destroyedServiceStaysEnabledAndSilent() {
        val core = VpnCore(enabled = false)
        core.run(Event.Start, ready)
        assertEquals(
            listOf(Action.Shutdown, Action.Publish(Phase.OFF)),
            core.step(Event.Destroyed, 0),
        )
        assertEquals(emptyList<Action>(), core.step(parked, 0))
        assertEquals(emptyList<Action>(), core.step(Event.Underlay(wifi), 0))
    }
}

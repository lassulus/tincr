package io.github.tincr

import io.github.tincr.VpnCore.Action
import io.github.tincr.VpnCore.Event
import io.github.tincr.VpnCore.Network
import io.github.tincr.VpnCore.Phase
import io.github.tincr.WakeLocks.Purpose
import io.github.tincr.ui.Link
import io.github.tincr.ui.link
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
    private val released = Action.Release(Purpose.CHECK)
    private val checkLater = Action.CheckLater(VpnCore.CHECK_MS)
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
    fun nothingIsConnectedWhileThePhoneIsOffline() {
        for (phase in listOf(Phase.ON, Phase.ASLEEP)) {
            assertEquals(Link.Connecting, link(phase, online = false, anyPeer = true))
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
        assertTrue(Action.Publish(Phase.OFF, VpnCore.REVOKED) in revoked)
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
    fun openingTheAppHurriesTincdButNeverStartsIt() {
        val core = running()
        core.step(Event.Underlay(wifi), 0)
        // Ends the backoff after an outage.
        assertEquals(listOf(Action.Report("wifi")), core.step(Event.Refresh, 0))
        core.step(parked, 0)
        // Checks the doorbell or looks for one. Moving it needs a new network.
        assertEquals(listOf(Action.Keepalive), core.step(Event.Refresh, 0))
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
            listOf(released, Action.CheckLater(VpnCore.SECOND_CHECK_MS)),
            core.step(Event.Unsent(Action.Forward(dns)), 0),
        )
        assertEquals(listOf(Action.Keepalive), core.step(Event.CheckDue, 0))
        assertEquals(listOf(Action.Forward(dns), released, checkLater), core.step(Event.Answer(0), 0))
        assertEquals(listOf(released, checkLater), core.step(Event.Answer(0), 0))
    }

    @Test
    fun hungTincdIsStartedAgain() {
        val core = running()
        val late = VpnCore.RESTART_AFTER_MS
        // Once may be a busy phone.
        core.step(Event.Answer(null), late)
        core.step(Event.Answer(0), late + 7_000)
        assertFalse(Action.Shutdown in core.step(Event.Answer(null), late + 14_000))
        assertEquals(listOf(Action.Keepalive), core.step(Event.CheckDue, late + 16_000))
        assertEquals(
            listOf(Action.Shutdown, Action.Publish(Phase.STARTING), Action.Launch),
            core.step(Event.Answer(null), late + 21_000),
        )
    }

    @Test
    fun deadTincdIsNotTakenForAHungOne() {
        val core = running()
        // Its socket refuses at once, before its exit is known.
        core.step(Event.Unsent(Action.Forward(emptyList())), 0)
        assertFalse(Action.Shutdown in core.step(Event.Answer(null), 0))
        assertTrue(Action.Publish(Phase.OFF, "tincd exited (1): ${ready.text}") in core.step(Event.Exited(1), 0))
    }

    @Test
    fun hungTincdIsReplacedWhileThePhoneSleeps() {
        val core = running()
        val late = VpnCore.RESTART_AFTER_MS
        core.step(parked, 0)
        // The alarm asks from now on.
        assertEquals(emptyList<Action>(), core.step(Event.CheckDue, late))
        assertEquals(
            listOf(
                Action.Hold(Purpose.CHECK, Doorbell.CHECK_LOCK_MS),
                Action.CheckLater(VpnCore.SECOND_CHECK_MS),
            ),
            core.step(Event.Answer(null), late),
        )
        assertEquals(listOf(Action.Keepalive), core.step(Event.CheckDue, late))
        val awake = Action.Hold(Purpose.EXCHANGE, Doorbell.EXCHANGE_LOCK_MS)
        assertEquals(
            listOf(awake, Action.Shutdown, awake, Action.Publish(Phase.STARTING), Action.Launch),
            core.step(Event.Answer(null), late + VpnCore.SECOND_CHECK_MS),
        )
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
    }

    @Test
    fun awakeTincdNeedsNeitherLockNorAlarm() {
        val core = running()
        val unlock = listOf(released, checkLater)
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
        assertEquals(listOf(hold, Action.Publish(Phase.ON), checkLater), core.step(wake, 0))
        assertEquals(
            listOf(Action.Release(Purpose.EXCHANGE)),
            core.step(Event.Line("[INFO  tincd::ondemand] Traffic flows both ways"), 0),
        )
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

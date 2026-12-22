package io.github.tincr

import io.github.tincr.WakeLocks.Purpose

// Milliseconds until the UI asks tincd for its nodes again, null for not
// at all. Asleep and off nobody is reachable, and connected little changes.
fun pollDelayMillis(phase: VpnCore.Phase, connected: Boolean): Long? = when {
    phase != VpnCore.Phase.ON -> null
    connected -> 15_000
    else -> 1_000
}

// The one owner of the VPN service's state. TincrVpnService feeds every
// event to step() on one thread and carries out the actions it returns.
// `enabled` is the user's wish as it was stored when the process started.
class VpnCore(private var enabled: Boolean) {
    enum class Phase { OFF, STARTING, ON, ASLEEP, STOPPING }

    // The network below the VPN, as tincd is told about it.
    data class Network(val handle: Long, val id: String, val validated: Boolean)

    sealed interface Event {
        // The user, or Android for an Always-on VPN.
        data object Start : Event

        // Android recreated the service after it killed the process.
        data object Resume : Event
        data object Stop : Event
        data object Revoked : Event
        data object Destroyed : Event
        data object Alarm : Event

        // The user opened the app.
        data object Refresh : Event

        // tincd starts, and is told the network of the last Underlay.
        data object Launched : Event

        // Something on the way up did not work.
        data class Failed(val reason: String) : Event
        // `dns`: the resolvers of that network.
        data class Underlay(val network: Network?, val dns: List<String> = emptyList()) : Event
        data class Line(val text: String) : Event
        data class Exited(val code: Int) : Event

        // tincd's answer to Keepalive, null for none.
        data class Answer(val seconds: Int?) : Event

        // tincd did not take this Report or Forward.
        data class Unsent(val action: Action) : Event
        data object CheckDue : Event
    }

    sealed interface Action {
        // Go to the foreground, open the tun and start tincd. Reports
        // Failed, or tincd's lines and exit.
        data object Launch : Action

        // Stop tincd, also one left by a dead process, close the tun,
        // cancel the alarm and drop all wake locks.
        data object Shutdown : Action
        data class Report(val networkId: String) : Action

        // Where tincd sends lookups that are not for the mesh. Android
        // has no split DNS, so the VPN's DNS server gets them all.
        data class Forward(val dns: List<String>) : Action
        data object Keepalive : Action

        // CheckDue after this time awake, instead of an earlier one.
        data class CheckLater(val millis: Long) : Action
        data class SetAlarm(val millis: Long) : Action
        data class Hold(val purpose: Purpose, val millis: Long) : Action
        data class Release(val purpose: Purpose) : Action

        // Store whether a new process should bring the VPN back.
        data class Remember(val enabled: Boolean) : Action
        data class Publish(val phase: Phase, val error: String? = null) : Action

        // Leave the foreground and stop the service.
        data object Finish : Action
    }

    private sealed interface State {
        data object Off : State
        data object Starting : State
        data class On(val since: Long) : State
        data object Dead : State
    }

    private data class Sent(val network: Network?)

    private var state: State = State.Off
    private var asleep = false
    private var network: Network? = null

    // What tincd knows. Null: it has to be told again.
    private var sent: Sent? = null
    private var dns: List<String> = emptyList()
    private var sentDns: List<String>? = null
    private var lastLine: String? = null

    // When tincd first failed to answer since its last answer.
    private var silentSince: Long? = null

    // A sleeping tincd was told of a network. False until it asks a
    // relay again: a park line before that is of an earlier move.
    private var moveAsked: Boolean? = null

    fun step(event: Event, now: Long): List<Action> {
        val out = ArrayList<Action>()
        if (event is Event.Underlay) {
            network = event.network
            dns = event.dns
        }
        if (event is Event.Line) lastLine = event.text
        // The service took the lock for a check that will not happen.
        if (event == Event.Alarm && state !is State.On) out += Action.Release(Purpose.CHECK)
        when (val s = state) {
            State.Dead -> {}
            State.Off -> off(event, out)
            State.Starting -> starting(event, now, out)
            is State.On -> on(s, event, now, out)
        }
        return out
    }

    private fun off(event: Event, out: MutableList<Action>) {
        when (event) {
            Event.Start -> {
                remember(true, out)
                launch(out)
            }
            // An alarm outlives the process that set it. It may bring
            // the VPN back, but never one the user turned off.
            Event.Resume, Event.Alarm -> if (enabled) launch(out) else out += Action.Finish
            Event.Refresh -> out += Action.Finish
            Event.Stop, Event.Revoked -> stop(null, out)
            is Event.Failed -> stop(event.reason, out)
            Event.Destroyed -> state = State.Dead
            else -> {}
        }
    }

    private fun starting(event: Event, now: Long, out: MutableList<Action>) {
        when (event) {
            is Event.Line -> if (Doorbell.event(event.text) == Doorbell.Event.READY) {
                state = State.On(now)
                asleep = false
                moveAsked = null
                sentDns = null
                out += Action.Publish(Phase.ON)
                sync(out)
                out += Action.Keepalive
            }
            Event.Launched -> sent = Sent(network)
            else -> common(event, out)
        }
    }

    private fun on(s: State.On, event: Event, now: Long, out: MutableList<Action>) {
        when (event) {
            is Event.Line -> when (Doorbell.event(event.text)) {
                Doorbell.Event.WAKE -> {
                    asleep = false
                    out += Action.Hold(Purpose.EXCHANGE, Doorbell.EXCHANGE_LOCK_MS)
                    out += Action.Publish(Phase.ON)
                    out += Action.CheckLater(CHECK_MS)
                }
                Doorbell.Event.ANSWERED -> out += Action.Release(Purpose.EXCHANGE)
                Doorbell.Event.SLEEP -> {
                    asleep = true
                    out += Action.Hold(Purpose.EXCHANGE, Doorbell.EXCHANGE_LOCK_MS)
                    out += Action.Publish(Phase.ASLEEP)
                }
                Doorbell.Event.ASKING -> if (moveAsked == false) moveAsked = true
                // tincd has a new check planned: the alarm follows.
                Doorbell.Event.PARKED -> {
                    sleeping(out)
                    out += Action.Keepalive
                    settled(moveAsked == true, out)
                }
                // Not Keepalive: it would start the next search at once.
                Doorbell.Event.NO_DOORBELL -> {
                    sleeping(out)
                    out += Action.SetAlarm(Doorbell.ALARM_FLOOR_SECS * 1000L)
                    settled(moveAsked != null, out)
                }
                Doorbell.Event.READY, null -> {}
            }
            Event.Alarm -> {
                sync(out)
                out += Action.Keepalive
            }
            is Event.Answer -> {
                if (event.seconds == null) return unanswered(s, now, out)
                silentSince = null
                sync(out)
                if (asleep) {
                    // The lock stays: a parked tincd has sent a PING.
                    Doorbell.alarmDelayMillis(event.seconds)?.let { out += Action.SetAlarm(it) }
                } else {
                    out += Action.Release(Purpose.CHECK)
                    out += Action.CheckLater(CHECK_MS)
                }
            }
            is Event.Underlay -> sync(out)
            is Event.Unsent -> {
                if (event.action is Action.Report) sent = null else sentDns = null
                unanswered(s, now, out)
            }
            // Asleep the alarm asks.
            Event.CheckDue -> if (!asleep || silentSince != null) out += Action.Keepalive
            // After an outage tincd may be minutes from its next try.
            Event.Refresh -> if (asleep) {
                out += Action.Keepalive
            } else {
                sent = null
                sync(out)
            }
            Event.Start, Event.Resume ->
                out += Action.Publish(if (asleep) Phase.ASLEEP else Phase.ON)
            is Event.Exited -> failed(s, exitReason(event.code), now, out)
            else -> common(event, out)
        }
    }

    // A hung tincd takes the network and the VPN's DNS with it. One
    // missing answer may be a busy phone, or a dead tincd whose exit is
    // about to arrive.
    private fun unanswered(s: State.On, now: Long, out: MutableList<Action>) {
        val since = silentSince ?: now.also { silentSince = it }
        if (now - since >= SECOND_CHECK_MS) return failed(s, "tincd does not answer.", now, out)
        out += if (asleep) Action.Hold(Purpose.CHECK, Doorbell.CHECK_LOCK_MS)
        else Action.Release(Purpose.CHECK)
        out += Action.CheckLater(SECOND_CHECK_MS)
    }

    // A tincd that ran for a while gets another try. One that fails
    // young would fail again.
    private fun failed(s: State.On, reason: String, now: Long, out: MutableList<Action>) {
        if (now - s.since < RESTART_AFTER_MS) return stop(reason, out)
        val hold = Action.Hold(Purpose.EXCHANGE, Doorbell.EXCHANGE_LOCK_MS)
        // Stopping a hung tincd takes seconds, and Shutdown drops the locks.
        if (asleep) out += hold
        out += Action.Shutdown
        if (asleep) out += hold
        launch(out)
    }

    private fun common(event: Event, out: MutableList<Action>) {
        when (event) {
            Event.Stop -> stop(null, out)
            Event.Revoked -> stop(REVOKED, out)
            is Event.Failed -> stop(event.reason, out)
            is Event.Exited -> stop(exitReason(event.code), out)
            // Android may recreate the service: `enabled` stays.
            Event.Destroyed -> {
                state = State.Dead
                out += Action.Shutdown
                out += Action.Publish(Phase.OFF)
            }
            else -> {}
        }
    }

    // An OnDemand tincd starts asleep and says so only by looking for
    // a doorbell.
    private fun sleeping(out: MutableList<Action>) {
        if (asleep) return
        asleep = true
        out += Action.Publish(Phase.ASLEEP)
    }

    // tincd has parked or given up for now.
    private fun settled(moved: Boolean, out: MutableList<Action>) {
        out += Action.Release(Purpose.EXCHANGE)
        if (!moved) return
        moveAsked = null
        out += Action.Release(Purpose.NETWORK)
    }

    private fun launch(out: MutableList<Action>) {
        state = State.Starting
        lastLine = null
        silentSince = null
        sent = Sent(null)
        out += Action.Publish(Phase.STARTING)
        out += Action.Launch
    }

    // The one way off.
    private fun stop(error: String?, out: MutableList<Action>) {
        state = State.Off
        out += Action.Publish(Phase.STOPPING)
        // First, in case the process dies during the shutdown.
        remember(false, out)
        out += Action.Shutdown
        out += Action.Publish(Phase.OFF, error)
        out += Action.Finish
    }

    private fun remember(on: Boolean, out: MutableList<Action>) {
        if (enabled == on) return
        enabled = on
        out += Action.Remember(on)
    }

    // On a new network tincd redials past its backoff, or asleep moves
    // its doorbell. An empty id says the network is gone, so tincd does
    // not blame its keepalive interval for the doorbell that went with it.
    private fun sync(out: MutableList<Action>) {
        if (sent != Sent(network)) {
            sent = Sent(network)
            // Awake, tincd redials by itself and the traffic that keeps
            // it awake keeps the phone awake.
            if (asleep) {
                moveAsked = false
                out += Action.Hold(Purpose.NETWORK, Doorbell.EXCHANGE_LOCK_MS)
            }
            out += Action.Report(network?.id.orEmpty())
        }
        if (sentDns != dns) {
            sentDns = dns
            out += Action.Forward(dns)
        }
    }

    private fun exitReason(code: Int) =
        "tincd exited ($code)" + lastLine?.let { ": $it" }.orEmpty()

    companion object {
        const val REVOKED = "Android took the VPN permission away."
        const val RESTART_AFTER_MS = 60_000L
        const val CHECK_MS = 60_000L
        const val SECOND_CHECK_MS = 2_000L
    }
}

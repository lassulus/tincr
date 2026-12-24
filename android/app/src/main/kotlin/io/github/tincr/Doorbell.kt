package io.github.tincr

// What the app does for tincd's doorbell, the one connection an OnDemand
// tincd keeps while it sleeps (docs/design/ondemand.md). The decisions are
// here, free of Android classes. TincrVpnService acts on them.
object Doorbell {
    // Doze lets an app without the exact-alarm permission through 7 times
    // an hour. tincd may want a check sooner. The relay's probes keep the
    // NAT mapping open meanwhile, and the check only finds a dead path late.
    const val ALARM_FLOOR_SECS = 9 * 60

    // Long enough for the check's PING to be answered or to time out.
    const val CHECK_LOCK_MS = 10_000L

    // Waking dials, handshakes and exchanges keys, going to sleep may
    // dial and then ask for a doorbell. tincd bounds each step at 10 s.
    // Its timers count suspend, so beyond these exchanges it needs no lock.
    const val EXCHANGE_LOCK_MS = 25_000L

    enum class Event { READY, WAKE, SLEEP, ANSWERED, ASKING, PARKED, NO_DOORBELL }

    // tincd prints Ready once its control socket is up, and the wake
    // line before it answers the relay.
    fun event(line: String): Event? = when {
        line.endsWith("] Ready") -> Event.READY
        "Waking up: " in line -> Event.WAKE
        "Traffic flows both ways" in line -> Event.ANSWERED
        "going to sleep" in line -> Event.SLEEP
        " to hold our doorbell" in line -> Event.ASKING
        " holds our doorbell" in line -> Event.PARKED
        "No doorbell" in line -> Event.NO_DOORBELL
        else -> null
    }

    // Milliseconds until the next REQ_KEEPALIVE, given tincd's answer to
    // this one: seconds until its next check, 0 for none planned, -1 for
    // a tincd without OnDemand (null: stop asking).
    fun alarmDelayMillis(answer: Int): Long? =
        if (answer < 0) null else maxOf(answer, ALARM_FLOOR_SECS) * 1000L

    // What tincd keys its keepalive interval on. The SSID of a Wi-Fi needs
    // the location permission, its router's addresses do not.
    fun networkId(wifi: Boolean, cellular: Boolean, operator: String?, routers: List<String>): String = when {
        wifi -> "wifi:" + routers.joinToString("+")
        cellular -> "cell:" + operator.orEmpty().filter { it.isLetterOrDigit() }
        else -> "other"
    }
}

package io.github.tincr

import io.github.tincr.VpnCore.Event
import java.io.File
import java.io.IOException
import java.time.Instant
import java.time.LocalDate
import java.time.ZoneId

// One thing that costs battery.
data class Record(
    val kind: Kind,
    // Unix time in seconds.
    val at: Long,
    val network: String,
    val screenOn: Boolean,
    // Time awake, or for a check the time to the next one.
    val seconds: Long = 0,
    val bytes: Long = 0,
    // From waking up to the first answer, null if none came.
    val delayMillis: Long? = null,
    // Another device woke this one.
    val incoming: Boolean = false,
    // The package that sent or got the first packet, if known.
    val app: String = "",
    // The device at the other end and what was asked for: `10.0.0.2 TCP 22`.
    val peer: String = "",
) {
    // AWAKE goes on with the WAKE before it. MOVE is a doorbell that
    // had to move.
    enum class Kind { WAKE, AWAKE, CHECK, MOVE }

    val awake get() = if (kind == Kind.WAKE || kind == Kind.AWAKE) seconds else 0

    val cause get() = app.ifEmpty { peer.substringBefore(' ') }

    override fun toString() = listOf(
        kind, at, network, if (screenOn) 1 else 0, seconds, bytes, delayMillis ?: "", if (incoming) 1 else 0, app, peer,
    ).joinToString("\t")

    companion object {
        const val HEADER = "kind\tat\tnetwork\tscreen\tseconds\tbytes\tdelay_ms\tincoming\tapp\tpeer"

        // Null for a line cut short or from another version.
        fun parse(line: String): Record? {
            val f = line.split('\t')
            if (f.size != 10) return null
            return Record(
                Kind.entries.find { it.name == f[0] } ?: return null, f[1].toLongOrNull() ?: return null, f[2],
                f[3] == "1", f[4].toLongOrNull() ?: return null, f[5].toLongOrNull() ?: return null,
                f[6].toLongOrNull(), f[7] == "1", f[8], f[9],
            )
        }
    }
}

// A packet as tincd logs it: `TCP 10.0.0.1:40000 -> 10.0.0.2:22`.
class Flow(val protocol: String, val from: String, val to: String) {
    private val ports = protocol == "TCP" || protocol == "UDP"

    // The sender's port is a new one every time.
    val service = if (ports) "$protocol ${to.substringAfterLast(':')}" else protocol

    fun host(end: String) = if (ports) end.substringBeforeLast(':').trim('[', ']') else end

    companion object {
        private val FLOW = Regex("""(\w+) (\S+) -> (\S+)""")

        fun parse(line: String): Flow? = FLOW.find(line)?.destructured?.let { (p, from, to) -> Flow(p, from, to) }
    }
}

// Turns the events of VpnCore into records.
class StatsRecorder(private val phone: Phone) {
    interface Phone {
        // Unix time in seconds.
        fun time(): Long

        // Milliseconds since boot, suspend included.
        fun clock(): Long
        fun screenOn(): Boolean

        // Sent and received by this app since boot.
        fun bytes(): Long

        // The package that has this connection.
        fun app(protocol: String, local: String, remote: String): String?
    }

    private class Open(var record: Record, val since: Long, val bytes: Long)

    private var network = ""
    private var open: Open? = null
    private var parked = false
    private var checking = false

    fun step(event: Event): Record? {
        when (event) {
            // Without the operator.
            is Event.Underlay -> {
                val id = event.network?.id.orEmpty().substringBefore(':')
                return if (id == network) null else split(id)
            }
            is Event.Line -> return line(event.text)
            Event.Alarm -> checking = open == null
            is Event.Answer -> return answer(event.seconds ?: 0)
            Event.Stop, Event.Revoked, Event.Destroyed, is Event.Exited, is Event.Failed -> return asleep()
            else -> {}
        }
        return null
    }

    // While awake VpnCore asks every minute. A long time is recorded in
    // parts, so it shows before it ends and survives a killed process.
    private fun answer(seconds: Int): Record? {
        val check = checking
        checking = false
        val now = open
        return when {
            now == null -> if (check && seconds > 0) record(Record.Kind.CHECK).copy(seconds = seconds.toLong()) else null
            phone.clock() - now.since < PART_MS -> null
            else -> split()
        }
    }

    // Records the time awake so far. The rest becomes a record of its own.
    private fun split(nextNetwork: String = network): Record? {
        val done = open?.let { asleep() }
        network = nextNetwork
        if (done != null) open(record(Record.Kind.AWAKE).copy(incoming = done.incoming, app = done.app, peer = done.peer))
        return done
    }

    private fun line(text: String): Record? {
        val event = Doorbell.event(text)
        val now = open
        when {
            // A hung tincd is replaced without an Exited.
            event == Doorbell.Event.SLEEP || event == Doorbell.Event.READY -> return asleep()
            event == Doorbell.Event.PARKED -> {
                val moved = parked
                parked = true
                if (moved) return record(Record.Kind.MOVE)
            }
            event == Doorbell.Event.WAKE && now == null -> {
                val flow = Flow.parse(text)
                val wake = record(Record.Kind.WAKE).copy(incoming = flow == null)
                open(if (flow == null) wake else wake.causedBy(flow, flow.from, flow.to))
            }
            now == null -> {}
            event == Doorbell.Event.ANSWERED -> now.record = now.record.copy(delayMillis = phone.clock() - now.since)
            "First packet: " in text -> Flow.parse(text)?.let { now.record = now.record.causedBy(it, it.to, it.from) }
        }
        return null
    }

    private fun Record.causedBy(flow: Flow, local: String, remote: String) = copy(
        app = phone.app(flow.protocol, local, remote).orEmpty(), peer = "${flow.host(remote)} ${flow.service}",
    )

    private fun open(record: Record) {
        open = Open(record, phone.clock(), phone.bytes())
    }

    private fun asleep(): Record? {
        parked = false
        val done = open ?: return null
        open = null
        return done.record.copy(seconds = (phone.clock() - done.since) / 1000, bytes = phone.bytes() - done.bytes)
    }

    private fun record(kind: Record.Kind) = Record(kind, phone.time(), network, phone.screenOn())

    private companion object {
        const val PART_MS = 5 * 60_000L
    }
}

// Lies with the network and goes with it.
class StatsFile(dir: File, private val maxBytes: Int = 1024 * 1024) {
    private val file = File(dir, "stats.tsv")

    fun append(record: Record) {
        try {
            if (file.length() >= maxBytes) {
                // Renamed, as the app may be reading the old one.
                val shorter = File(file.path + ".tmp")
                shorter.writeText(file.tail(maxBytes / 2) + "\n")
                shorter.renameTo(file)
            }
            file.appendText("$record\n")
        } catch (_: IOException) {
        }
    }

    fun read(): List<Record> = try {
        file.readLines().mapNotNull(Record::parse)
    } catch (_: IOException) {
        emptyList()
    }

    // An intent holds less than 1 MB.
    fun export(): String = Record.HEADER + "\n" + if (file.isFile) file.tail(200 * 1024) else ""
}

// An interval that spans midnight counts for both days.
fun List<Record>.splitAtMidnight(zone: ZoneId): List<Record> = flatMap {
    val midnight = Instant.ofEpochSecond(it.at).atZone(zone).toLocalDate().plusDays(1).atStartOfDay(zone).toEpochSecond()
    val after = it.at + it.awake - midnight
    if (after <= 0) listOf(it)
    else listOf(it.copy(seconds = it.awake - after), it.copy(kind = Record.Kind.AWAKE, at = midnight, seconds = after))
}

// Seconds awake on `today` and up to 6 days before it, oldest first. None
// before the first record.
fun List<Record>.awakePerDay(today: LocalDate, zone: ZoneId): List<Pair<LocalDate, Long>> {
    val awake = groupBy({ Instant.ofEpochSecond(it.at).atZone(zone).toLocalDate() }, { it.awake })
    val first = awake.keys.minOrNull() ?: return emptyList()
    return (6L downTo 0L).map(today::minusDays).filter { it >= first }.map { it to awake[it].orEmpty().sum() }
}

data class Cause(val name: String, val seconds: Long, val first: Record)

// Who kept this device awake the longest.
fun List<Record>.causes(name: (Record) -> String): List<Cause> =
    filter { it.awake > 0 && it.cause.isNotEmpty() }
        // A device has several addresses, and two apps can share a label.
        .groupBy { it.app to if (it.app.isEmpty()) name(it) else "" }
        .map { (_, records) -> Cause(name(records.first()), records.sumOf { it.awake }, records.first()) }
        .sortedByDescending { it.seconds }.take(3)

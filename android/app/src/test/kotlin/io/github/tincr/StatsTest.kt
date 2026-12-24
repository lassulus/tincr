package io.github.tincr

import io.github.tincr.Record.Kind
import io.github.tincr.VpnCore.Event
import java.nio.file.Files
import java.time.LocalDate
import java.time.ZoneId
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

private const val OD = "[INFO  tincd::ondemand]"

class StatsTest {
    private var now = 0L
    private var sent = 0L
    private val recorder = StatsRecorder(object : StatsRecorder.Phone {
        override fun time() = now
        override fun clock() = now * 1000
        override fun screenOn() = false
        override fun bytes() = sent
        override fun app(protocol: String, local: String, remote: String) =
            "org.browser".takeIf { local == "10.0.0.1:40000" }
    })

    private fun line(text: String) = recorder.step(Event.Line("$OD $text"))

    private fun recorded(records: List<Record?>) = records.filterNotNull().map { it.kind to it.seconds }

    @Test
    fun recordsWakeUps() {
        recorder.step(Event.Underlay(VpnCore.Network(1, "cell:26201", true)))
        now = 100
        assertNull(line("Waking up: packet from the device: TCP 10.0.0.1:40000 -> 10.0.0.2:22"))
        now = 101
        line("Traffic flows both ways")
        now = 130
        sent = 5000
        val own = Record(Kind.WAKE, 100, "cell", false, 30, 5000, 1000, false, "org.browser", "10.0.0.2 TCP 22")
        assertEquals(own, line("No traffic for 20 seconds, going to sleep"))

        line("Waking up: WAKE from relay")
        line("First packet: TCP [fd00::2]:50000 -> [fd00::1]:22")
        val other = Record(Kind.WAKE, 130, "cell", false, incoming = true, peer = "fd00::2 TCP 22")
        assertEquals(other, recorder.step(Event.Stop))
        assertNull(recorder.step(Event.Exited(0)))
    }

    @Test
    fun recordsLongWakeUpsInParts() {
        line("Waking up: WAKE from relay")
        line("First packet: ICMP 10.0.0.2 -> 10.0.0.1 type 8")
        val records = (1..11).map {
            now += 60
            recorder.step(Event.Answer(0))
        } + recorder.step(Event.Underlay(VpnCore.Network(1, "wifi", true))) + run {
            now += 30
            line("going to sleep")
        }
        assertEquals(listOf(Kind.WAKE to 300L, Kind.AWAKE to 300L, Kind.AWAKE to 60L, Kind.AWAKE to 30L), recorded(records))
        assertEquals(listOf("", "", "", "wifi"), records.filterNotNull().map { it.network })
        assertEquals(listOf("10.0.0.2 ICMP"), records.filterNotNull().map { it.peer }.distinct())
    }

    @Test
    fun aHungTincdIsNotAwakeForever() {
        line("Waking up: WAKE from relay")
        now = 70
        assertNull(recorder.step(Event.Answer(null)))
        assertEquals(70L, recorder.step(Event.Line("[INFO  tincd] Ready"))?.seconds)
        now = 9000
        assertNull(line("relay holds our doorbell"))
        assertNull(recorder.step(Event.Stop))
    }

    @Test
    fun recordsChecksAndMovesOnlyAsleep() {
        val asleep = listOf(
            line("relay holds our doorbell"),
            recorder.step(Event.Answer(540)),
            recorder.step(Event.Alarm),
            recorder.step(Event.Answer(540)),
            recorder.step(Event.Answer(540)),
            line("other holds our doorbell"),
        )
        assertEquals(listOf(Kind.CHECK to 540L, Kind.MOVE to 0L), recorded(asleep))

        line("Waking up: WAKE from other")
        recorder.step(Event.Alarm)
        assertNull(recorder.step(Event.Answer(540)))
        line("going to sleep")
        assertNull(line("other holds our doorbell"))
    }

    @Test
    fun fileKeepsTheNewest() {
        val dir = Files.createTempDirectory("stats").toFile()
        val file = StatsFile(dir, maxBytes = 1000)
        val record = Record(Kind.CHECK, 0, "wifi", true, 540)
        repeat(100) { file.append(record.copy(at = it.toLong())) }
        val read = file.read()
        assertTrue(read.size in 10..50)
        assertEquals((100L - read.size until 100L).map { record.copy(at = it) }, read)
        dir.deleteRecursively()
    }

    @Test
    fun sumsDaysAndCauses() {
        val day = LocalDate.of(2026, 3, 2)
        val zone = ZoneId.of("Europe/Berlin")
        val midnight = day.atStartOfDay(zone).toEpochSecond()
        val browser = Record(Kind.WAKE, midnight, "wifi", true, 5, app = "org.browser")
        val server = Record(Kind.WAKE, midnight - 1, "wifi", true, 60, incoming = true, peer = "10.0.0.2 TCP 22")
        val fork = browser.copy(seconds = 7, app = "org.fork")
        val records = listOf(server, browser, browser.copy(kind = Kind.AWAKE), browser.copy(kind = Kind.CHECK, seconds = 540), fork)
            .splitAtMidnight(zone)
        assertEquals(1, records.count { it.peer.isNotEmpty() && it.kind == Kind.WAKE })
        assertEquals(listOf(day.minusDays(1) to 1L, day to 76L), records.awakePerDay(day, zone))
        val causes = records.causes { if (it.app.isEmpty()) "server" else "Browser" }
        assertEquals(listOf("server" to 60L, "Browser" to 10L, "Browser" to 7L), causes.map { it.name to it.seconds })
    }
}

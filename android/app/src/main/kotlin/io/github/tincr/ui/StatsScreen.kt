package io.github.tincr.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Share
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import io.github.tincr.Cause
import io.github.tincr.R
import io.github.tincr.Record
import java.time.LocalDate
import java.time.format.TextStyle

// Awake for this long in a day is worth a warning. A guess, not measured.
private const val BUSY_SECONDS = 2 * 3600L

@Composable
fun StatsScreen(state: StatsState, onShare: () -> Unit, onBack: () -> Unit) {
    val today = state.days.lastOrNull()?.second ?: 0
    val awake = stringResource(R.string.awake_today, duration(today))
    val (title, hint) = when {
        !state.on -> R.string.off to stringResource(R.string.stats_off)
        !state.sleeps -> R.string.never_sleeps to stringResource(R.string.never_sleeps_hint)
        state.days.isEmpty() -> R.string.no_stats to stringResource(R.string.no_stats_hint)
        today >= BUSY_SECONDS -> R.string.stats_busy to awake
        else -> R.string.stats_saving to awake
    }
    ScrollPage(Modifier.fullScreen(), Arrangement.spacedBy(12.dp)) {
        BackTitle(stringResource(R.string.statistics), onBack)
        Title(stringResource(title), Modifier.fillMaxWidth())
        Muted(hint, Modifier.fillMaxWidth(), TextAlign.Start)
        if (state.days.isEmpty()) return@ScrollPage
        Card {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(stringResource(R.string.last_week), color = palette.muted, fontSize = 14.sp)
                Days(state.days)
                Causes(state.causes, state.tip)
            }
        }
        var open by rememberSaveable { mutableStateOf(false) }
        if (open) Numbers(state.today, onShare) else TextLink(stringResource(R.string.details_and_sharing)) { open = true }
    }
}

@Composable
private fun Days(days: List<Pair<LocalDate, Long>>) {
    val locale = LocalConfiguration.current.locales[0]
    // A calm week has only short bars.
    val full = days.maxOf { it.second }.coerceAtLeast(BUSY_SECONDS)
    days.forEach { (day, seconds) ->
        val time = duration(seconds)
        val spoken = day.dayOfWeek.getDisplayName(TextStyle.FULL, locale) + ": " + time
        Row(Modifier.clearAndSetSemantics { contentDescription = spoken }, verticalAlignment = Alignment.CenterVertically) {
            Text(day.dayOfWeek.getDisplayName(TextStyle.SHORT, locale), Modifier.width(3.5f.em), fontSize = 14.sp)
            Box(Modifier.weight(1f)) {
                Box(
                    Modifier.fillMaxWidth(seconds.toFloat() / full).height(12.dp)
                        .background(if (seconds >= BUSY_SECONDS) palette.amber else palette.blue, RoundedCornerShape(6.dp)),
                )
            }
            Text(time, Modifier.width(6.5f.em), fontSize = 14.sp, textAlign = TextAlign.End)
        }
    }
}

// For text of 14.sp. Large fonts do not grow in proportion.
private val Float.em @Composable get() = with(LocalDensity.current) { 14.sp.toDp() } * this

@Composable
private fun Causes(causes: List<Cause>, tip: Int?) {
    val top = causes.firstOrNull() ?: return
    Text(stringResource(R.string.causes), Modifier.padding(top = 8.dp), color = palette.muted, fontSize = 14.sp)
    causes.forEach {
        Row(Modifier.semantics(mergeDescendants = true) {}, Arrangement.spacedBy(8.dp)) {
            Text(
                it.name, Modifier.weight(1f), fontSize = 16.sp, fontWeight = FontWeight.SemiBold,
                maxLines = 2, overflow = TextOverflow.Ellipsis,
            )
            Text(duration(it.seconds), color = palette.muted, fontSize = 16.sp)
        }
    }
    if (tip != null && top.seconds >= BUSY_SECONDS) Muted(stringResource(tip, top.name), align = TextAlign.Start)
}

@Composable
private fun Numbers(today: List<Record>, onShare: () -> Unit) {
    val wakes = today.filter { it.kind == Record.Kind.WAKE }
    Card {
        Column(verticalArrangement = Arrangement.spacedBy(14.dp)) {
            Text(stringResource(R.string.today), fontSize = 16.sp, fontWeight = FontWeight.SemiBold)
            Fact(
                stringResource(R.string.wake_ups),
                stringResource(R.string.wake_ups_value, wakes.size, wakes.count { !it.screenOn }),
            )
            Fact(stringResource(R.string.awake_mobile), duration(today.filter { it.network == "cell" }.sumOf { it.awake }))
            Fact(stringResource(R.string.checks), "${today.count { it.kind == Record.Kind.CHECK }}")
        }
    }
    BigButton(stringResource(R.string.share_stats), Icons.Filled.Share, primary = false, onShare)
    Muted(stringResource(R.string.share_stats_hint))
}

@Composable
private fun duration(seconds: Long): String {
    val minutes = ((seconds + 59) / 60).toInt()
    return if (minutes < 60) stringResource(R.string.minutes_value, minutes)
    else stringResource(R.string.hours_value, minutes / 60, minutes % 60)
}

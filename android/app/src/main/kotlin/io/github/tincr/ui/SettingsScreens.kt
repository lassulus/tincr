package io.github.tincr.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import io.github.tincr.R

@Composable
fun SettingsScreen(
    state: SettingsState,
    leaving: Boolean,
    error: JoinError?,
    onJoinOther: () -> Unit,
    onStats: () -> Unit,
    onLog: () -> Unit,
    onLeave: () -> Unit,
    onBack: () -> Unit,
) {
    var ask by rememberSaveable { mutableStateOf(false) }
    ScrollPage(Modifier.fullScreen(), Arrangement.spacedBy(12.dp)) {
        BackTitle(stringResource(R.string.settings), onBack)
        Card {
            Column(verticalArrangement = Arrangement.spacedBy(14.dp)) {
                Fact(stringResource(R.string.network), state.network)
                Fact(stringResource(R.string.this_device), state.device)
                Fact(stringResource(R.string.address), state.addresses.joinToString("\n"))
                Fact(stringResource(R.string.invited_by), state.inviter)
            }
        }
        Entry(stringResource(R.string.join_another), onJoinOther)
        Entry(stringResource(R.string.statistics), onStats)
        Entry(stringResource(R.string.log), onLog)
        if (leaving) {
            Muted(stringResource(R.string.leaving))
        } else {
            TextButton({ ask = true }, Modifier.heightIn(min = 48.dp)) {
                Text(stringResource(R.string.leave_this), color = palette.red, fontSize = 16.sp, fontWeight = FontWeight.SemiBold)
            }
        }
        error?.let { ErrorText(it) }
        Muted("tincr ${state.version}")
    }
    if (ask) LeaveDialog(state.network, { ask = false; onLeave() }, { ask = false })
}

@Composable
fun Fact(name: String, value: String) {
    Column {
        Text(name, color = palette.muted, fontSize = 14.sp)
        SelectionContainer { Text(value, fontSize = 16.sp, lineHeight = 22.sp) }
    }
}

@Composable
private fun Entry(label: String, onClick: () -> Unit) {
    Card(onClick) {
        Text(label, Modifier.weight(1f), fontSize = 16.sp)
        Chevron()
    }
}

@Composable
fun LeaveDialog(network: String, onLeave: () -> Unit, onDismiss: () -> Unit) {
    AlertDialog(
        onDismiss,
        title = { Text(stringResource(R.string.leave_title, network)) },
        text = { Text(stringResource(R.string.leave_hint)) },
        confirmButton = { TextButton(onLeave) { Text(stringResource(R.string.leave), color = palette.red) } },
        dismissButton = { TextButton(onDismiss) { Text(stringResource(R.string.stay)) } },
    )
}

// The newest line comes first.
@Composable
fun LogScreen(log: String, onBack: () -> Unit) {
    ScrollPage(Modifier.fullScreen()) {
        BackTitle(stringResource(R.string.log), onBack)
        Spacer(Modifier.height(12.dp))
        SelectionContainer {
            Text(
                log.lines().asReversed().joinToString("\n"), Modifier.fillMaxWidth(),
                fontFamily = FontFamily.Monospace, fontSize = 11.sp, lineHeight = 15.sp,
            )
        }
    }
}

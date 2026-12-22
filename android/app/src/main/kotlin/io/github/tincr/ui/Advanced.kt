package io.github.tincr.ui

import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

// The newest line comes first.
@Composable
fun LogScreen(log: String, onBack: () -> Unit) {
    ScrollPage(Modifier.fullScreen()) {
        BackTitle("Log", onBack)
        Spacer(Modifier.height(12.dp))
        SelectionContainer {
            Text(
                log.lines().asReversed().joinToString("\n"), Modifier.fillMaxWidth(),
                fontFamily = FontFamily.Monospace, fontSize = 11.sp, lineHeight = 15.sp,
            )
        }
    }
}

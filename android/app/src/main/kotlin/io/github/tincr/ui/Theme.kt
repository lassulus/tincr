package io.github.tincr.ui

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.ReadOnlyComposable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color

// `soft` colours are the background for text and icons in the colour itself.
class Palette(
    val dark: Boolean,
    val background: Color,
    val card: Color,
    val line: Color,
    val text: Color,
    val muted: Color,
    val mutedSoft: Color,
    val blue: Color,
    val blueSoft: Color,
    val onBlue: Color,
    val green: Color,
    val greenSoft: Color,
    val amber: Color,
    val amberSoft: Color,
    val red: Color,
) {
    companion object {
        val Light = Palette(
            dark = false,
            background = Color(0xFFF4F5F7),
            card = Color.White,
            line = Color(0xFFE5E7EB),
            text = Color(0xFF16181D),
            muted = Color(0xFF596170),
            mutedSoft = Color(0xFFE9EBEF),
            blue = Color(0xFF2057D6),
            blueSoft = Color(0xFFDBEAFE),
            onBlue = Color.White,
            green = Color(0xFF166534),
            greenSoft = Color(0xFFDCFCE7),
            amber = Color(0xFF92400E),
            amberSoft = Color(0xFFFEF3C7),
            red = Color(0xFFB42318),
        )
        val Dark = Palette(
            dark = true,
            background = Color(0xFF111318),
            card = Color(0xFF1C1F26),
            line = Color(0xFF343944),
            text = Color(0xFFE6E8EC),
            muted = Color(0xFFA3AAB8),
            mutedSoft = Color(0xFF2A2E37),
            blue = Color(0xFF8AB4FF),
            blueSoft = Color(0xFF1E2F52),
            onBlue = Color(0xFF0B1F45),
            green = Color(0xFF6EE7A0),
            greenSoft = Color(0xFF143524),
            amber = Color(0xFFFCD48A),
            amberSoft = Color(0xFF3B2A10),
            red = Color(0xFFFFB4A9),
        )
    }
}

private val LocalPalette = staticCompositionLocalOf { Palette.Light }

val palette: Palette
    @Composable @ReadOnlyComposable
    get() = LocalPalette.current

@Composable
fun TincrTheme(content: @Composable () -> Unit) {
    val p = if (isSystemInDarkTheme()) Palette.Dark else Palette.Light
    val base = if (p.dark) darkColorScheme() else lightColorScheme()
    CompositionLocalProvider(LocalPalette provides p) {
        MaterialTheme(
            base.copy(
                primary = p.blue,
                onPrimary = p.onBlue,
                background = p.background,
                onBackground = p.text,
                surface = p.background,
                onSurface = p.text,
                onSurfaceVariant = p.muted,
                surfaceContainer = p.card,
                surfaceContainerHigh = p.card,
                secondaryContainer = p.blueSoft,
                onSecondaryContainer = p.blue,
                outline = p.muted,
                outlineVariant = p.line,
                error = p.red,
            ),
        ) { CompositionLocalProvider(LocalContentColor provides p.text, content = content) }
    }
}

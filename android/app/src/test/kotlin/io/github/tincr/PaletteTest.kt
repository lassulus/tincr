package io.github.tincr

import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.luminance
import io.github.tincr.ui.Palette
import org.junit.Assert.assertTrue
import org.junit.Test

class PaletteTest {
    private fun contrast(a: Color, b: Color): Float {
        val (dark, light) = listOf(a.luminance(), b.luminance()).sorted()
        return (light + 0.05f) / (dark + 0.05f)
    }

    // 4.5:1 is what WCAG asks for small text.
    @Test
    fun textIsReadable() {
        for (p in listOf(Palette.Light, Palette.Dark)) {
            val pairs = mapOf(
                "blue button" to (p.onBlue to p.blue),
                "blue" to (p.blue to p.blueSoft),
                "green" to (p.green to p.greenSoft),
                "amber" to (p.amber to p.amberSoft),
                "muted" to (p.muted to p.mutedSoft),
            ) + listOf(p.background, p.card).flatMapIndexed { i, bg ->
                mapOf("text" to p.text, "muted" to p.muted, "blue" to p.blue, "red" to p.red)
                    .map { (name, c) -> "$name on $i" to (c to bg) }
            }
            for ((name, pair) in pairs) {
                val c = contrast(pair.first, pair.second)
                assertTrue("$name, dark ${p.dark}: $c", c >= 4.5f)
            }
        }
    }
}

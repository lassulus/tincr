package io.github.tincr.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Link
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.res.colorResource
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.lifecycle.compose.LifecycleResumeEffect
import com.google.zxing.BarcodeFormat
import com.journeyapps.barcodescanner.BarcodeView
import com.journeyapps.barcodescanner.CameraPreview
import com.journeyapps.barcodescanner.DefaultDecoderFactory
import io.github.tincr.Join
import io.github.tincr.R

@Composable
fun OnboardingScreen(onScan: () -> Unit, onLink: () -> Unit) {
    ScrollPage(Modifier.fullScreen(), Arrangement.SpaceEvenly) {
        Column(horizontalAlignment = Alignment.CenterHorizontally) {
            Box(
                Modifier.size(88.dp).clip(RoundedCornerShape(24.dp)).background(colorResource(R.color.icon_background)),
                contentAlignment = Alignment.Center,
            ) { Icon(painterResource(R.drawable.ic_mesh), null, Modifier.size(64.dp), tint = Color.White) }
            Spacer(Modifier.height(20.dp))
            Title("Welcome to tincr")
            Spacer(Modifier.height(10.dp))
            Muted("Someone in your family or team can invite you to their network.")
        }
        Column(Modifier.padding(vertical = 24.dp), Arrangement.spacedBy(14.dp)) {
            BigButton("Scan invitation code", Icons.Filled.QrCodeScanner, primary = true, onScan)
            BigButton("I got an invitation link", Icons.Filled.Link, primary = false, onLink)
        }
        Muted("No account. No sign-up. The invitation is all you need.")
    }
}

// `current`: the network to leave for the new one. `onBack` cancels a
// running join.
@Composable
fun JoinScreen(
    state: JoinState,
    current: String?,
    onLink: (String) -> Unit,
    onScan: () -> Unit,
    onJoin: () -> Unit,
    onBack: () -> Unit,
) {
    // From a tapped link, a scan or a paste: nothing left to explain.
    val complete = Join.parseLink(state.link) != null
    ScrollPage(Modifier.fullScreen()) {
        BackTitle(
            when {
                complete -> "Join this network?"
                current == null -> "Join a network"
                else -> "Join another network"
            },
            onBack,
        )
        Spacer(Modifier.height(20.dp))
        if (current != null) {
            Muted("This device is in $current and can only be in one network. It leaves $current once it has joined the new one.")
            Spacer(Modifier.height(16.dp))
        }
        if (!complete) {
            Muted("Paste the invitation link. It looks like tinc://join/… and works once.")
            Spacer(Modifier.height(20.dp))
        }
        OutlinedTextField(
            state.link, onLink, Modifier.fillMaxWidth(), enabled = state.step == JoinStep.IDLE, singleLine = true,
            label = { Text("Invitation link") }, isError = state.error != null,
            supportingText = { state.error?.let { ErrorText(it) } },
        )
        Spacer(Modifier.height(20.dp))
        if (state.step == JoinStep.IDLE) {
            BigButton(
                if (current == null) "Join network" else "Join and leave $current",
                Icons.Filled.Link, primary = true, onJoin,
            )
            Spacer(Modifier.height(14.dp))
            BigButton("Scan a code instead", Icons.Filled.QrCodeScanner, primary = false, onScan)
        } else {
            CircularProgressIndicator()
            Spacer(Modifier.height(12.dp))
            Muted("Joining…")
            Spacer(Modifier.height(20.dp))
            BigButton("Cancel", Icons.Filled.Close, primary = false, onBack)
        }
    }
}

@Composable
fun ErrorText(error: JoinError) {
    var details by rememberSaveable(error) { mutableStateOf(false) }
    Column {
        Text(error.text, color = palette.red, fontSize = 16.sp, lineHeight = 22.sp)
        if (details) {
            SelectionContainer {
                Text(error.details, color = palette.muted, fontFamily = FontFamily.Monospace, fontSize = 12.sp)
            }
        } else if (error.details.isNotEmpty()) {
            TextLink("Details") { details = true }
        }
    }
}

// Reports every code it sees. `wrongCode`: the last one was no invitation.
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun ScanScreen(wrongCode: Boolean, onCode: (String) -> Unit, onLink: () -> Unit, onBack: () -> Unit) {
    var works by remember { mutableStateOf(true) }
    val (hint, color) = when {
        !works -> "The camera does not work. Maybe another app is using it." to palette.red
        wrongCode -> "This is not an invitation code." to palette.red
        else -> "Point the camera at the invitation code." to palette.text
    }
    Column(Modifier.fullScreen().fillMaxSize()) {
        Camera(onCode, { works = it }, Modifier.weight(1f).fillMaxWidth())
        Column(Modifier.fillMaxWidth().padding(horizontal = 24.dp, vertical = 12.dp), horizontalAlignment = Alignment.CenterHorizontally) {
            Text(hint, color = color, fontSize = 17.sp, lineHeight = 22.sp)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(16.dp)) {
                TextButton(onLink) { Text("Paste a link instead") }
                TextButton(onBack) { Text("Cancel") }
            }
        }
    }
}

@Composable
private fun Camera(onCode: (String) -> Unit, onWorks: (Boolean) -> Unit, modifier: Modifier) {
    var view by remember { mutableStateOf<BarcodeView?>(null) }
    AndroidView(
        { context ->
            BarcodeView(context).apply {
                decoderFactory = DefaultDecoderFactory(listOf(BarcodeFormat.QR_CODE))
                decodeContinuous { onCode(it.text) }
                addStateListener(object : CameraPreview.StateListener {
                    override fun previewSized() {}
                    override fun previewStarted() = onWorks(true)
                    override fun previewStopped() {}
                    override fun cameraError(error: Exception) = onWorks(false)
                    override fun cameraClosed() {}
                })
                view = this
            }
        },
        modifier,
    )
    LifecycleResumeEffect(view) {
        view?.resume()
        onPauseOrDispose { view?.pause() }
    }
}

@Composable
fun CameraDeniedDialog(onSettings: () -> Unit, onLink: () -> Unit, onDismiss: () -> Unit) {
    AlertDialog(
        onDismiss,
        title = { Text("Camera not allowed") },
        text = {
            Text(
                "tincr needs the camera only to scan the invitation code. " +
                    "You can allow it in the settings, or paste the invitation link instead.",
            )
        },
        confirmButton = { TextButton(onSettings) { Text("Open settings") } },
        dismissButton = { TextButton(onLink) { Text("Paste a link") } },
    )
}

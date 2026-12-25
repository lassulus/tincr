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
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.res.colorResource
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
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
            Title(stringResource(R.string.welcome))
            Spacer(Modifier.height(10.dp))
            Muted(stringResource(R.string.welcome_hint))
        }
        Column(Modifier.padding(vertical = 24.dp), Arrangement.spacedBy(14.dp)) {
            BigButton(stringResource(R.string.scan_invitation), Icons.Filled.QrCodeScanner, primary = true, onScan)
            BigButton(stringResource(R.string.got_link), Icons.Filled.Link, primary = false, onLink)
        }
        Muted(stringResource(R.string.no_account))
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
    onImport: () -> Unit,
    onJoin: () -> Unit,
    onBack: () -> Unit,
) {
    // From a tapped link, a scan or a paste: nothing left to explain.
    val complete = Join.parseLink(state.link) != null
    ScrollPage(Modifier.fullScreen()) {
        BackTitle(
            when {
                complete -> stringResource(R.string.join_this)
                current == null -> stringResource(R.string.join_a)
                else -> stringResource(R.string.join_another)
            },
            onBack,
        )
        Spacer(Modifier.height(20.dp))
        if (current != null) {
            Muted(stringResource(R.string.one_network, current))
            Spacer(Modifier.height(16.dp))
        }
        if (!complete) {
            Muted(stringResource(R.string.paste_hint))
            Spacer(Modifier.height(20.dp))
        }
        OutlinedTextField(
            state.link, onLink, Modifier.fillMaxWidth(), enabled = state.step == JoinStep.IDLE, singleLine = true,
            label = { Text(stringResource(R.string.invitation_link)) }, isError = state.error != null,
            supportingText = { state.error?.let { ErrorText(it) } },
        )
        Spacer(Modifier.height(20.dp))
        if (state.step == JoinStep.IDLE) {
            BigButton(
                if (current == null) stringResource(R.string.join) else stringResource(R.string.join_and_leave, current),
                Icons.Filled.Link, primary = true, onJoin,
            )
            Spacer(Modifier.height(14.dp))
            BigButton(stringResource(R.string.scan_instead), Icons.Filled.QrCodeScanner, primary = false, onScan)
            if (!complete) TextLink(stringResource(R.string.import_file), onImport)
        } else {
            CircularProgressIndicator()
            Spacer(Modifier.height(12.dp))
            Muted(stringResource(R.string.joining))
            Spacer(Modifier.height(20.dp))
            BigButton(stringResource(R.string.cancel), Icons.Filled.Close, primary = false, onBack)
        }
    }
}

@Composable
fun ErrorText(error: JoinError) {
    Column {
        Text(stringResource(error.text), color = palette.red, fontSize = 16.sp, lineHeight = 22.sp)
        Details(error.details)
    }
}

// Reports every code it sees. `wrongCode`: the last one was no invitation.
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun ScanScreen(wrongCode: Boolean, onCode: (String) -> Unit, onLink: () -> Unit, onBack: () -> Unit) {
    var works by remember { mutableStateOf(true) }
    val (hint, color) = when {
        !works -> stringResource(R.string.camera_broken) to palette.red
        wrongCode -> stringResource(R.string.wrong_code) to palette.red
        else -> stringResource(R.string.point_camera) to palette.text
    }
    Column(Modifier.fullScreen().fillMaxSize()) {
        Camera(onCode, { works = it }, Modifier.weight(1f).fillMaxWidth())
        Column(Modifier.fillMaxWidth().padding(horizontal = 24.dp, vertical = 12.dp), horizontalAlignment = Alignment.CenterHorizontally) {
            Text(hint, color = color, fontSize = 17.sp, lineHeight = 22.sp)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(16.dp)) {
                TextButton(onLink) { Text(stringResource(R.string.paste_instead)) }
                TextButton(onBack) { Text(stringResource(R.string.cancel)) }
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
        title = { Text(stringResource(R.string.camera_denied)) },
        text = { Text(stringResource(R.string.camera_denied_hint)) },
        confirmButton = { TextButton(onSettings) { Text(stringResource(R.string.open_settings)) } },
        dismissButton = { TextButton(onLink) { Text(stringResource(R.string.paste_link)) } },
    )
}

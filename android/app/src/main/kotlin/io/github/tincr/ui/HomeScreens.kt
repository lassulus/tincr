package io.github.tincr.ui

import android.os.Build
import android.widget.Toast
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.HelpOutline
import androidx.compose.material.icons.filled.Group
import androidx.compose.material.icons.filled.PowerSettingsNew
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material.icons.filled.Share
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp

enum class Tab(val label: String, val icon: ImageVector) {
    Home("Home", Icons.Filled.PowerSettingsNew),
    Devices("Devices", Icons.Filled.Group),
    Help("Help", Icons.AutoMirrored.Filled.HelpOutline),
}

// A phone on its side: put things next to each other. Half of an upright
// screen is as low, but too narrow for that.
@Composable
private fun flat() = LocalConfiguration.current.run { screenHeightDp < 480 && screenWidthDp >= 480 }

@Composable
fun MainScreen(
    state: HomeState,
    tab: Tab,
    onTab: (Tab) -> Unit,
    onToggle: () -> Unit,
    onHelpReport: () -> Unit,
    onSettings: () -> Unit,
    onVpnSettings: () -> Unit,
) {
    val body = @Composable {
        when (tab) {
            Tab.Home -> HomeTab(state, onToggle, { onTab(Tab.Devices) }, onSettings, onVpnSettings)
            Tab.Devices -> DevicesTab(state, onVpnSettings)
            Tab.Help -> HelpTab(onHelpReport)
        }
    }
    if (flat()) {
        Row(Modifier.fullScreen()) {
            NavigationRail(containerColor = palette.background) {
                Tab.entries.forEach {
                    NavigationRailItem(it == tab, { onTab(it) }, { Icon(it.icon, null) }, label = { Text(it.label) })
                }
            }
            body()
        }
    } else {
        Scaffold(
            containerColor = palette.background,
            bottomBar = {
                NavigationBar {
                    Tab.entries.forEach {
                        NavigationBarItem(it == tab, { onTab(it) }, { Icon(it.icon, null) }, label = { Text(it.label) })
                    }
                }
            },
        ) { pad -> Box(Modifier.padding(pad)) { body() } }
    }
}

@Composable
private fun HomeTab(
    state: HomeState,
    onToggle: () -> Unit,
    onDevices: () -> Unit,
    onSettings: () -> Unit,
    onVpnSettings: () -> Unit,
) {
    ScrollPage(arrangement = Arrangement.SpaceBetween) {
        Column {
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                Title(state.network, Modifier.weight(1f))
                IconButton(onSettings) { Icon(Icons.Filled.Settings, "Settings", tint = palette.muted) }
            }
            state.notice?.let { NoticeBanner(it, onVpnSettings) }
        }
        if (flat()) {
            Row(Modifier.padding(vertical = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                PowerButton(state.link, onToggle)
                Spacer(Modifier.width(24.dp))
                Column(horizontalAlignment = Alignment.CenterHorizontally) {
                    Status(state)
                    Spacer(Modifier.height(16.dp))
                    DevicesCard(state, onDevices)
                }
            }
        } else {
            Column(Modifier.padding(vertical = 24.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                PowerButton(state.link, onToggle)
                Spacer(Modifier.height(28.dp))
                Status(state)
            }
            DevicesCard(state, onDevices)
        }
    }
}

@Composable
private fun PowerButton(link: Link, onToggle: () -> Unit) {
    val (ring, soft) = when (link) {
        Link.Connected, Link.Sleeping -> palette.green to palette.greenSoft
        Link.Connecting -> palette.blue to palette.blueSoft
        Link.Off -> palette.muted to palette.mutedSoft
    }
    Box(
        Modifier.size(if (flat()) 140.dp else 180.dp).clip(CircleShape).background(soft)
            .border(10.dp, ring, CircleShape)
            .toggleable(link != Link.Off, role = Role.Switch) { onToggle() }
            .semantics {
                contentDescription = "VPN"
                stateDescription = headline(link)
            },
        contentAlignment = Alignment.Center,
    ) { Icon(Icons.Filled.PowerSettingsNew, null, tint = ring, modifier = Modifier.size(64.dp)) }
}

private fun headline(link: Link) = when (link) {
    Link.Connected -> "You’re connected"
    Link.Connecting -> "Connecting…"
    Link.Sleeping -> "Ready"
    Link.Off -> "Not connected"
}

@Composable
private fun Status(state: HomeState) {
    Title(headline(state.link))
    Spacer(Modifier.height(8.dp))
    Muted(
        when (state.link) {
            Link.Connected -> (if (state.onlineCount == state.devices.size) "The other devices can be reached."
            else "The devices that are online can be reached.") +
                if (state.notice == null) " Everything else works as usual." else ""
            Link.Connecting -> if (state.notice == null) "This usually takes a few seconds." else "tincr keeps trying."
            Link.Sleeping -> "Saving battery. The other devices are reached as soon as you need them."
            Link.Off -> "Tap the button to connect."
        },
    )
}

@Composable
private fun DevicesCard(state: HomeState, onDevices: () -> Unit) {
    Card(onDevices) {
        val live = state.link == Link.Connected
        Box(
            Modifier.size(10.dp).clip(CircleShape)
                .background(if (live && state.onlineCount > 0) palette.green else palette.muted),
        )
        Spacer(Modifier.width(12.dp))
        Text(
            if (live) "${state.onlineCount} of ${state.devices.size} devices online"
            else "${state.devices.size} devices",
            fontSize = 15.sp, modifier = Modifier.weight(1f),
        )
        Chevron()
    }
}

@Composable
private fun DevicesTab(state: HomeState, onVpnSettings: () -> Unit) {
    LazyColumn(
        Modifier.fillMaxSize().padding(horizontal = 24.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        item {
            Title("Devices", Modifier.padding(top = 24.dp, bottom = 10.dp))
            state.notice?.let { NoticeBanner(it, onVpnSettings) }
            if (state.devices.any { it.address != null }) {
                Muted("Tap a device to copy its address.", Modifier.padding(top = 8.dp), TextAlign.Start)
            }
        }
        items(state.devices, { it.name }) { DeviceRow(it) }
        item { Spacer(Modifier.height(14.dp)) }
    }
}

@Composable
private fun DeviceRow(d: Device) {
    val clipboard = LocalClipboardManager.current
    val context = LocalContext.current
    val copy = { address: String ->
        clipboard.setText(AnnotatedString(address))
        // Newer versions show it themselves.
        if (Build.VERSION.SDK_INT < 33) Toast.makeText(context, "$address copied", Toast.LENGTH_SHORT).show()
    }
    Card(d.address?.let { { copy(it) } }) {
        Box(
            Modifier.size(44.dp).clip(CircleShape).background(palette.blueSoft),
            contentAlignment = Alignment.Center,
        ) { Text(d.name.take(1).uppercase(), color = palette.blue, fontWeight = FontWeight.Bold, fontSize = 17.sp) }
        Spacer(Modifier.width(14.dp))
        Column(Modifier.weight(1f)) {
            Text(d.name, fontSize = 16.sp, fontWeight = FontWeight.SemiBold)
            val second = listOfNotNull("This device".takeIf { d.self }, d.address).joinToString(" · ")
            if (second.isNotEmpty()) Text(second, fontSize = 14.sp, lineHeight = 20.sp, color = palette.muted)
        }
        d.online?.let { Pill(it) }
    }
}

@Composable
private fun Pill(online: Boolean) {
    Text(
        if (online) "online" else "offline",
        color = if (online) palette.green else palette.muted,
        fontSize = 13.sp, fontWeight = FontWeight.Bold,
        modifier = Modifier.padding(start = 8.dp).clip(RoundedCornerShape(50))
            .background(if (online) palette.greenSoft else palette.mutedSoft)
            .padding(horizontal = 10.dp, vertical = 4.dp),
    )
}

@Composable
private fun HelpTab(onHelpReport: () -> Unit) {
    ScrollPage {
        Title("Help", Modifier.fillMaxWidth().padding(top = 8.dp))
        Spacer(Modifier.height(16.dp))
        Muted(
            "If something doesn’t work, share a help report with the person who invited you. " +
                "It contains the app’s log, with the names and internet addresses of devices in your network.",
            Modifier.fillMaxWidth(), TextAlign.Start,
        )
        Spacer(Modifier.height(20.dp))
        BigButton("Share help report", Icons.Filled.Share, primary = true, onHelpReport)
    }
}

@Composable
private fun NoticeBanner(n: Notice, onVpnSettings: () -> Unit) {
    Column(
        Modifier.padding(top = 12.dp).fillMaxWidth()
            .clip(RoundedCornerShape(14.dp)).background(palette.amberSoft).padding(14.dp),
    ) {
        Text(n.title, color = palette.amber, fontSize = 16.sp, fontWeight = FontWeight.Bold)
        Spacer(Modifier.height(2.dp))
        Text(n.body, color = palette.amber, fontSize = 15.sp, lineHeight = 21.sp)
        if (n.vpnSettings) TextLink("Open VPN settings", onVpnSettings)
        Details(n.details)
    }
}

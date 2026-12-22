package io.github.tincr

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Handler
import android.os.Looper
import kotlinx.coroutines.channels.awaitClose
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.callbackFlow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.launch

private const val FIRST_ANSWER_MS = 1_000L

// Whether any network other than a VPN is there. Our own VPN always is, also
// as the `activeNetwork`. Collect it on the main thread, like the callbacks.
fun online(context: Context): Flow<Boolean> = callbackFlow {
    val networks = mutableSetOf<Network>()
    val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) {
            networks += network
            trySend(true)
        }

        override fun onLost(network: Network) {
            networks -= network
            trySend(networks.isNotEmpty())
        }
    }
    val request = NetworkRequest.Builder()
        .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
        .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
        .build()
    val cm = context.getSystemService(ConnectivityManager::class.java)
    cm.registerNetworkCallback(request, callback, Handler(Looper.getMainLooper()))
    // Without a network no callback comes.
    launch {
        delay(FIRST_ANSWER_MS)
        if (networks.isEmpty()) trySend(false)
    }
    awaitClose { cm.unregisterNetworkCallback(callback) }
}.distinctUntilChanged()

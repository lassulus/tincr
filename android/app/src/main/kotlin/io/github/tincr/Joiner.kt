package io.github.tincr

import android.content.Context
import android.net.ConnectivityManager
import android.os.Process.SIGNAL_KILL
import android.os.Process.sendSignal
import androidx.annotation.StringRes
import io.github.tincr.ui.JoinError
import io.github.tincr.ui.JoinState
import io.github.tincr.ui.JoinStep
import java.io.File
import java.io.IOException
import java.io.InputStream
import java.nio.file.Files
import kotlin.concurrent.thread
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update

// Owns which network the app is in: the only join, and leaving. Activities
// come and go meanwhile. They call it on the main thread.
//
// `tincd ctl` works in `tmp` and can be killed at any time. It writes tinc.conf
// there last, once this device is a member, so that file alone decides whether
// we joined. Until then `tmp` stays for the next try with the same link.
class Joiner(
    private val dir: File,
    private val tincd: File,
    private val online: () -> Boolean,
    // Runs a change of `dir` with the VPN off, and keeps it off meanwhile.
    private val whileStopped: (() -> Unit) -> Unit,
) {
    private val tmp = File(dir.parentFile, dir.name + ".join")
    private val linkOfTmp = File(tmp, "join.link")
    private val log = File(tmp, "join.log")
    private val old = File(dir.parentFile, dir.name + ".old")
    private val imported = File(dir.parentFile, dir.name + ".import")

    init {
        // The app died while an import replaced the network.
        if (imported.exists() && !dir.exists()) old.renameTo(dir)
    }

    private val mutable = MutableStateFlow(JoinState(joined = File(dir, "tinc.conf").isFile))
    val state: StateFlow<JoinState> = mutable
    @Volatile private var cancelled = false

    init {
        // Have a private key. Left behind if the app died meanwhile.
        old.deleteRecursively()
        imported.deleteRecursively()
        if (tmp.exists()) {
            if (linkOfTmp.isFile) edit("tinc://join/" + linkOfTmp.readText())
            // tinc can outlive the app, but not for long.
            if (received() || orphans().isNotEmpty()) {
                open()
                join {
                    await({ orphans().isNotEmpty() }) { orphans().forEach { sendSignal(it, SIGNAL_KILL) } }
                    if (!received()) throw JoinError(R.string.join_failed, "The app was closed while joining.")
                }
            }
        }
    }

    // A running join keeps its link.
    fun open(link: String? = null) = mutable.update {
        if (it.step == JoinStep.JOINING) it.copy(open = true)
        else it.copy(open = true, link = link ?: it.link, error = null)
    }

    // The join screen was open when the process died. Null: a join ran, so
    // its link is here again, unless the join is over.
    internal fun restore(link: String?) {
        if (link != null || state.value.link.isNotEmpty()) open(link)
    }

    fun edit(link: String) = mutable.update { it.copy(link = link, error = null) }

    fun close() = mutable.update { it.copy(open = false, error = null) }

    fun start() {
        if (state.value.step != JoinStep.IDLE) return
        val url = Join.parseLink(state.value.link)
        if (url == null) {
            mutable.update { it.copy(error = JoinError(R.string.join_incomplete, "")) }
            return
        }
        join {
            if (!linkOfTmp.isFile || linkOfTmp.readText() != url) {
                tmp.deleteRecursively()
                tmp.mkdirs()
                linkOfTmp.writeText(url)
            }
            if (!received()) exchange(url)
        }
    }

    // Takes the network from a ConfigZip instead of an invitation.
    fun import(open: () -> InputStream) {
        if (state.value.step != JoinStep.IDLE) return
        work(JoinStep.JOINING, R.string.import_failed) {
            try {
                open().use { ConfigZip.unpack(it, imported) }
                if (cancelled) throw JoinError(R.string.import_failed, "")
                replace {
                    // A received invitation would replace it at the next start.
                    if (!tmp.deleteRecursively()) throw IOException("cannot delete $tmp")
                    Files.move(imported.toPath(), dir.toPath())
                }
            } finally {
                imported.deleteRecursively()
            }
            mutable.value = JoinState(joined = true)
        }
    }

    // A join that is complete by then counts.
    fun cancel() {
        cancelled = true
    }

    fun leave() {
        if (state.value.step != JoinStep.IDLE) return
        work(JoinStep.LEAVING, R.string.not_left) {
            replace {}
            mutable.update { JoinState(open = it.open, link = it.link) }
        }
    }

    private fun join(receive: () -> Unit) = work(JoinStep.JOINING, R.string.join_failed) {
        receive()
        cancelled = false
        adopt()
        mutable.value = JoinState(joined = true)
    }

    private fun work(step: JoinStep, @StringRes failed: Int, job: () -> Unit) {
        cancelled = false
        mutable.update { it.copy(step = step, error = null) }
        thread(name = "joiner", isDaemon = true) {
            try {
                job()
            } catch (e: JoinError) {
                stopped(e)
            } catch (e: IOException) {
                stopped(JoinError(failed, e.toString()))
            }
        }
    }

    private fun stopped(error: JoinError) = mutable.update {
        it.copy(step = JoinStep.IDLE, error = error.takeUnless { cancelled })
    }

    private fun exchange(url: String) {
        // Output goes to a file: tinc has to finish even if we die.
        // The prefix keeps a host like `--identity-only=x` from being an option.
        val p = ProcessBuilder(tincd.path, "ctl", "--batch", "-c", tmp.path, "join", "tinc://join/$url")
            .redirectErrorStream(true).redirectOutput(log).start()
        await(p::isAlive, p::destroy)
        if (received()) return
        val text = when (p.exitValue()) {
            2 -> if (online()) R.string.join_unreachable else R.string.join_offline
            3 -> R.string.join_refused
            else -> R.string.join_failed
        }
        // The inviter decides how much tinc has to complain about.
        throw JoinError(text, log.tail(4096).trim())
    }

    private fun await(running: () -> Boolean, kill: () -> Unit) {
        while (running()) {
            if (cancelled) kill()
            Thread.sleep(100)
        }
    }

    private fun orphans() = Tincd.pids(tmp, ctl = true)

    private fun received() = File(tmp, "tinc.conf").isFile

    private fun adopt() {
        try {
            Join.finish(tmp)
        } catch (e: JoinError) {
            // Not usable here, now or later.
            tmp.deleteRecursively()
            throw e
        }
        replace { Files.move(tmp.toPath(), dir.toPath()) }
        for (file in listOf(linkOfTmp, log)) File(dir, file.name).delete()
    }

    // Renames, so that a network is there or gone, never in between.
    private fun replace(next: () -> Unit) {
        whileStopped {
            synchronized(HostsBundle.lock) {
                if (dir.exists()) Files.move(dir.toPath(), old.toPath())
                try {
                    next()
                } catch (e: IOException) {
                    old.renameTo(dir)
                    throw e
                }
            }
        }
        old.deleteRecursively()
    }

    companion object {
        private var shared: Joiner? = null

        // An activity that is rebuilt in the same process has nothing to add.
        fun restore(context: Context, link: String?) {
            if (shared == null) get(context).restore(link)
        }

        fun get(context: Context): Joiner = shared ?: run {
            val app = context.applicationContext
            val connectivity = app.getSystemService(ConnectivityManager::class.java)
            Joiner(
                app.networkDir,
                File(app.applicationInfo.nativeLibraryDir, "libtincd.so"),
                online = { connectivity.activeNetwork != null },
                whileStopped = { change -> TincrVpnService.whileStopped(app, change) },
            )
        }.also { shared = it }
    }
}

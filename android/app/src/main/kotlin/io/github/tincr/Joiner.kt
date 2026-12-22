package io.github.tincr

import android.content.Context
import android.net.ConnectivityManager
import android.os.Process.SIGNAL_KILL
import android.os.Process.sendSignal
import io.github.tincr.ui.JoinError
import io.github.tincr.ui.JoinState
import io.github.tincr.ui.JoinStep
import java.io.File
import java.io.IOException
import java.nio.file.Files
import kotlin.concurrent.thread
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update

// Owns the only join of the app. Activities come and go while it runs. They
// call it on the main thread.
//
// `tinc` works in `tmp` and can be killed at any time. It writes tinc.conf
// there last, once this device is a member, so that file alone decides whether
// we joined. Until then `tmp` stays for the next try with the same link.
class Joiner(private val dir: File, private val tinc: File, private val online: () -> Boolean) {
    private val tmp = File(dir.parentFile, dir.name + ".join")
    private val linkOfTmp = File(tmp, "join.link")
    private val log = File(tmp, "join.log")
    private val mutable = MutableStateFlow(JoinState(joined = File(dir, "tinc.conf").isFile))
    val state: StateFlow<JoinState> = mutable
    @Volatile private var cancelled = false

    init {
        if (!state.value.joined && tmp.exists()) {
            if (linkOfTmp.isFile) open("tinc://join/" + linkOfTmp.readText())
            // tinc can outlive the app, but not for long.
            if (received() || orphans().isNotEmpty()) {
                work {
                    await({ orphans().isNotEmpty() }) { orphans().forEach { sendSignal(it, SIGNAL_KILL) } }
                    if (!received()) throw JoinError(JoinError.FAILED, "The app was closed while joining.")
                }
            }
        }
    }

    // A running join keeps its link.
    fun open(link: String? = null) = mutable.update {
        if (it.step != JoinStep.IDLE) it.copy(open = true)
        else it.copy(open = true, link = link ?: it.link, error = null)
    }

    // For an activity that is rebuilt, maybe in a new process.
    fun restore(link: String) {
        if (state.value.let { !it.joined && !it.open }) open(link)
    }

    fun edit(link: String) = mutable.update { it.copy(link = link, error = null) }

    fun close() = mutable.update { it.copy(open = false) }

    fun start() {
        if (state.value.joined || state.value.step != JoinStep.IDLE) return
        val url = Join.parseLink(state.value.link)
        if (url == null) {
            mutable.update { it.copy(error = JoinError(JoinError.INCOMPLETE, "")) }
            return
        }
        work {
            if (!linkOfTmp.isFile || linkOfTmp.readText() != url) {
                tmp.deleteRecursively()
                tmp.mkdirs()
                linkOfTmp.writeText(url)
            }
            if (!received()) exchange(url)
        }
    }

    // A join that is complete by then counts.
    fun cancel() {
        cancelled = true
    }

    private fun work(receive: () -> Unit) {
        cancelled = false
        mutable.update { it.copy(step = JoinStep.JOINING, error = null) }
        thread(name = "joiner", isDaemon = true) {
            try {
                receive()
                cancelled = false
                adopt()
                mutable.value = JoinState(joined = true)
            } catch (e: JoinError) {
                stopped(e)
            } catch (e: IOException) {
                stopped(JoinError(JoinError.FAILED, e.toString()))
            }
        }
    }

    private fun stopped(error: JoinError) = mutable.update {
        it.copy(step = JoinStep.IDLE, error = error.takeUnless { cancelled })
    }

    private fun exchange(url: String) {
        // Output goes to a file: tinc has to finish even if we die.
        // The prefix keeps a host like `--identity-only=x` from being an option.
        val p = ProcessBuilder(tinc.path, "--batch", "-c", tmp.path, "join", "tinc://join/$url")
            .redirectErrorStream(true).redirectOutput(log).start()
        await(p::isAlive, p::destroy)
        if (received()) return
        val text = when (p.exitValue()) {
            2 -> if (online()) JoinError.UNREACHABLE else JoinError.OFFLINE
            3 -> JoinError.REFUSED
            else -> JoinError.FAILED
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

    private fun orphans() = Tincd.pids(tmp, tinc.name)

    private fun received() = File(tmp, "tinc.conf").isFile

    private fun adopt() {
        try {
            Join.finish(tmp)
        } catch (e: JoinError) {
            // Not usable here, now or later.
            tmp.deleteRecursively()
            throw e
        }
        linkOfTmp.delete()
        log.delete()
        dir.deleteRecursively()
        Files.move(tmp.toPath(), dir.toPath())
    }

    companion object {
        private var shared: Joiner? = null

        fun get(context: Context): Joiner = shared ?: run {
            val app = context.applicationContext
            val connectivity = app.getSystemService(ConnectivityManager::class.java)
            Joiner(
                app.networkDir,
                File(app.applicationInfo.nativeLibraryDir, "libtinc.so"),
            ) { connectivity.activeNetwork != null }
        }.also { shared = it }
    }
}

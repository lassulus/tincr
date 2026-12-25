package io.github.tincr

import android.content.Context
import android.os.Process.sendSignal
import android.util.Log
import java.io.File
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

// Runs libtincd.so from nativeLibraryDir against a config dir. `onLine`
// sees every line tincd prints and `onExit` its exit code, whoever
// stopped it. Both run on the reader thread.
class Tincd(
    context: Context,
    private val dir: File,
    private val onLine: (String) -> Unit = {},
    private val onExit: (Int) -> Unit = {},
) {
    private val binary = File(context.applicationInfo.nativeLibraryDir, "libtincd.so")
    private val log = DaemonLog(dir)
    private var process: Process? = null

    val alive: Boolean
        get() = process?.isAlive == true

    // -D keeps tincd our child, so its exit is visible and stderr feeds
    // the log. `options` become `-o KEY=VALUE` and beat the config files.
    fun start(options: List<String> = emptyList()) {
        reap(dir)
        val p = ProcessBuilder(
            listOf(
                binary.absolutePath,
                "-D",
                "--config", dir.absolutePath,
                "--pidfile", File(dir, "tincd.pid").absolutePath,
            ) + options.flatMap { listOf("-o", it) },
        ).redirectErrorStream(true).start()
        process = p
        thread(name = "tincd-log", isDaemon = true) {
            p.inputStream.bufferedReader().forEachLine {
                onLine(it)
                Log.i(TAG, it)
                log.append(it)
            }
            onExit(p.waitFor())
        }
    }

    fun stop() {
        reap(dir)
        // Collects the zombie.
        process?.waitFor(2, TimeUnit.SECONDS)
        process = null
    }

    companion object {
        private const val TAG = "tincd"
        private const val SIGTERM = 15
        private const val SIGKILL = 9

        // Live tincd processes of this app, procfs shows no others.
        // With `dir` only those that run on it. `ctl`: the CLI in the same
        // binary, not the daemon.
        fun pids(dir: File? = null, ctl: Boolean = false): List<Int> =
            File("/proc").list().orEmpty().mapNotNull { it.toIntOrNull() }.filter { pid ->
                val argv = runCatching { File("/proc/$pid/cmdline").readText() }
                    .getOrDefault("").split('\u0000')
                argv[0].endsWith("/libtincd.so") && (argv.getOrNull(1) == "ctl") == ctl &&
                    (dir == null || dir.absolutePath in argv)
            }

        // Stops every tincd on `dir`. An exec'd daemon outlives the app
        // process and keeps the port and the tun fd, and its pidfile may
        // be gone, so the process list decides.
        fun reap(dir: File) {
            if (pids(dir).isEmpty()) return
            Log.i(TAG, "stopping tincd ${pids(dir)}")
            TincCtl(dir).request(TincCtl.REQ_STOP)
            for (signal in listOf(SIGTERM, SIGKILL)) {
                if (gone(dir, 3_000)) return
                pids(dir).forEach { sendSignal(it, signal) }
            }
            gone(dir, 2_000)
        }

        private fun gone(dir: File, ms: Long): Boolean {
            val deadline = System.currentTimeMillis() + ms
            while (System.currentTimeMillis() < deadline) {
                if (pids(dir).isEmpty()) return true
                Thread.sleep(100)
            }
            return pids(dir).isEmpty()
        }
    }
}

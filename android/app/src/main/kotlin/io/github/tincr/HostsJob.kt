package io.github.tincr

import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import android.util.Log
import java.io.File
import java.io.IOException
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

// Pulls the hosts bundle when Android sees a network and does not doze.
class HostsJob : JobService() {
    companion object {
        // Now and then once a day: the first period starts at once, also
        // when this replaces an earlier schedule.
        fun schedule(context: Context) {
            if (config(context).bundleUrl == null) return
            context.getSystemService(JobScheduler::class.java).schedule(
                JobInfo.Builder(1, ComponentName(context, HostsJob::class.java))
                    .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                    .setPeriodic(TimeUnit.DAYS.toMillis(1))
                    .build(),
            )
        }

        private fun config(context: Context) =
            NetworkConfig.load(File(context.filesDir, "networks/default"))
    }

    override fun onStartJob(params: JobParameters): Boolean {
        val config = config(this)
        val url = config.bundleUrl ?: return false
        thread(name = "tincr-hosts") {
            val failure = try {
                HostsBundle.pull(config.dir, url) { reload(config.dir) }
                null
            } catch (e: IOException) {
                Log.w("tincr", "hosts from $url: ${e.message}")
                e
            }
            // Android tries again, after 30 s and then ever later.
            jobFinished(params, failure != null)
        }
        return true
    }

    // A tincd that is still starting has read the old files but does not
    // answer yet.
    private fun reload(dir: File) {
        if (Tincd.pids(dir).isNotEmpty() && !TincCtl(dir).request(TincCtl.REQ_RELOAD)) {
            throw IOException("tincd did not reload")
        }
    }

    override fun onStopJob(params: JobParameters) = false
}

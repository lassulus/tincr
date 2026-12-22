package io.github.tincr

// Android gives one wake lock whose latest timeout replaces the earlier
// ones. Each purpose has its own deadline here, and the lock is due
// until the last of them, so one exchange ending does not cut another.
class WakeLocks {
    enum class Purpose {
        // The doorbell check an alarm started.
        CHECK,

        // tincd wakes up or goes to sleep. Ends when the packet that woke
        // it is answered, or when it is parked.
        EXCHANGE,

        // A sleeping tincd moves its doorbell to another network. Ends
        // when it is parked there.
        NETWORK,
    }

    private val until = HashMap<Purpose, Long>()

    // Both return how long the lock is still needed, 0 for not at all.
    fun hold(purpose: Purpose, millis: Long, now: Long): Long {
        until[purpose] = maxOf(until[purpose] ?: 0, now + millis)
        return remaining(now)
    }

    fun release(purpose: Purpose, now: Long): Long {
        until.remove(purpose)
        return remaining(now)
    }

    fun clear() = until.clear()

    private fun remaining(now: Long): Long =
        maxOf((until.values.maxOrNull() ?: 0) - now, 0)
}

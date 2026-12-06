package dev.wfy.app

/** Serializes disk writes and prevents a delayed writer from restoring an older snapshot. */
class DurableSnapshot<T : Any>(private val write: (T) -> Unit) {
    private var pending: T? = null
    @Synchronized fun update(snapshot: T) { pending = snapshot }
    @Synchronized fun flush() {
        val snapshot = pending ?: return
        write(snapshot)
        pending = null
    }
}

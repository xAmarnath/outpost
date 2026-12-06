package dev.wfy.app

import org.junit.Assert.*
import org.junit.Test
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

class DurableSnapshotTest {
    @Test fun backgroundFlushPersistsLatestEditAndDoesNotRepeatOldWrites() {
        val writes = mutableListOf<String>()
        val store = DurableSnapshot<String> { writes.add(it) }
        store.update("old draft")
        store.update("latest edit")
        store.flush() // Lifecycle flush before debounce expires.
        store.flush() // Delayed notification arriving afterward.
        assertEquals(listOf("latest edit"), writes)
    }

    @Test fun failedWriteRemainsPendingForRetry() {
        var failed = true
        var saved = ""
        val store = DurableSnapshot<String> { if (failed) throw IllegalStateException("disk unavailable") else saved = it }
        store.update("outbox request identity")
        assertThrows(IllegalStateException::class.java) { store.flush() }
        failed = false
        store.flush()
        assertEquals("outbox request identity", saved)
    }

    @Test fun lifecycleFlushCannotBeOverwrittenByOlderInFlightWrite() {
        val started = CountDownLatch(1)
        val release = CountDownLatch(1)
        val writes = mutableListOf<String>()
        val store = DurableSnapshot<String> {
            if (it == "old") { started.countDown(); check(release.await(5, TimeUnit.SECONDS)) }
            writes.add(it)
        }
        store.update("old")
        val delayed = thread { store.flush() }
        assertTrue(started.await(5, TimeUnit.SECONDS))
        val lifecycle = thread { store.update("latest"); store.flush() }
        release.countDown()
        delayed.join(5000); lifecycle.join(5000)
        assertFalse(delayed.isAlive); assertFalse(lifecycle.isAlive)
        assertEquals(listOf("old", "latest"), writes)
    }
}

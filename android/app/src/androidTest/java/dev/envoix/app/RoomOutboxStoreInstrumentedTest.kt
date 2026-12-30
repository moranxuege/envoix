package dev.envoix.app

import androidx.test.ext.junit.runners.AndroidJUnit4
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.nio.file.Files

@RunWith(AndroidJUnit4::class)
class RoomOutboxStoreInstrumentedTest {
    @Test
    fun restartExpiresOnlyInactiveEntriesAndSkipsExpiredClaimsBeforeCleanup() {
        val root = Files.createTempDirectory("envoix-room-outbox-expiry").toFile()
        var now = 1_000L
        try {
            val file = root.resolve("outbox.json")
            val store = RoomOutboxStore.forTesting(file) { now }

            fun enqueue(digit: String) = store.enqueue("room", digit.repeat(32), listOf("file"), 1, 0, 1L)

            val sending = enqueue("a")
            val queued = enqueue("b")
            val failed = enqueue("c")
            val claimed = requireNotNull(store.claimNext("room"))
            assertTrue(store.markTransferring(sending.id, requireNotNull(claimed.offerId), 42))
            now += RoomOutboxEntry.LIFETIME_MS - 1
            assertTrue(store.markNeedsAttention(failed.id, "check"))
            val fresh = enqueue("d")
            assertEquals(1L, store.refreshForExpiry().nextExpiryMs)
            now += 1
            assertFalse(store.retry(failed.id))
            assertEquals(fresh.id, store.claimNext("room")?.id)
            val snapshot = store.refreshForExpiry()
            assertEquals(setOf(queued.id, failed.id), snapshot.expired.map(RoomOutboxEntry::id).toSet())
            assertNull(snapshot.nextExpiryMs)
            assertTrue(store.refreshForExpiry().expired.isEmpty())

            val restored = RoomOutboxStore.forTesting(file) { now }
            assertEquals(2, restored.reconcileInterruptedAttempts())
            val afterRestart = restored.refreshForExpiry()
            assertEquals(sending.id, afterRestart.expired.single().id)
            assertEquals(fresh.id, restored.entries().single().id)
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun queueDemandFollowsOnlyRoomsWaitingForAnOfferOrReply() {
        val root = Files.createTempDirectory("envoix-room-outbox-demand").toFile()
        try {
            var now = 1_000L
            val store = RoomOutboxStore.forTesting(root.resolve("outbox.json")) { now }

            fun demand() = store.refreshForExpiry().queuedRelationships

            val first = store.enqueue("one", "1".repeat(32), listOf("first"), 1, 0, 1L)
            now++
            val second = store.enqueue("one", "2".repeat(32), listOf("second"), 1, 0, 1L)
            store.enqueue("two", "3".repeat(32), listOf("third"), 1, 0, 1L)
            store.reserveForSeal("draft", "4".repeat(32), listOf("draft"), 1, 0, 1L)
            assertEquals(setOf("one", "two"), demand())
            val offer = requireNotNull(store.claimNext("one")?.offerId)
            assertTrue(store.markNeedsAttention(second.id, "retry"))
            assertEquals(setOf("one", "two"), demand())
            assertTrue(store.markTransferring(first.id, offer, 42L))
            assertEquals(setOf("two"), demand())
            now += RoomOutboxEntry.LIFETIME_MS
            assertTrue(demand().isEmpty())
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun interruptedAtomicWriteStillProtectsThePreviousQueue() {
        val root = Files.createTempDirectory("envoix-room-recovery").toFile()
        try {
            val file = root.resolve("outbox.json")
            val store = RoomOutboxStore.forTesting(file) { 1_000L }
            val job = "a".repeat(32)
            store.enqueue("offline", job, listOf("file"), 1, 0, 1L)
            // Android 10 AtomicFile may leave only its last committed backup.
            check(file.renameTo(root.resolve("outbox.json.bak")))
            val restored = RoomOutboxStore.forTesting(file) { 1_000L }
            assertEquals(job, restored.entries().single().jobId)
            assertTrue(file.isFile)
            file.writeText("broken")
            assertTrue(runCatching { restored.entries() }.isFailure)
            assertEquals("broken", file.readText())
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun claimIsDurableAndStaleAttemptsRequireExplicitRetry() {
        val root = Files.createTempDirectory("envoix-room-outbox").toFile()
        var now = 1_000L
        try {
            val file = root.resolve("outbox.json")
            val store = RoomOutboxStore.forTesting(file) { now }
            val queued =
                store.enqueue(
                    relationshipId = "relationship-a",
                    jobId = "0123456789abcdef0123456789abcdef",
                    rootNames = listOf("Photos"),
                    itemCount = 2,
                    directoryCount = 0,
                    totalBytes = 4096,
                )

            now = 2_000L
            val claimed = store.claimNext("relationship-a")
            assertNotNull(claimed)
            assertEquals(queued.id, claimed?.id)
            assertEquals(RoomOutboxState.Offering, claimed?.state)
            assertNull(store.claimNext("relationship-a"))

            val restored = RoomOutboxStore.forTesting(file) { 3_000L }
            assertEquals(1, restored.reconcileInterruptedAttempts())
            val interrupted = restored.entries().single()
            assertEquals(RoomOutboxState.NeedsAttention, interrupted.state)
            assertTrue(interrupted.lastError.orEmpty().contains("interrupted"))

            assertTrue(restored.retry(interrupted.id))
            assertEquals(RoomOutboxState.Queued, restored.entries().single().state)
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun offerIdentityPreventsStaleCallbacksFromChangingANewerAttempt() {
        val root = Files.createTempDirectory("envoix-room-outbox-offer").toFile()
        try {
            val store = RoomOutboxStore.forTesting(root.resolve("outbox.json")) { 1_000L }
            val queued =
                store.enqueue(
                    relationshipId = "relationship-a",
                    jobId = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                    rootNames = listOf("one"),
                    itemCount = 1,
                    directoryCount = 0,
                    totalBytes = 1,
                )
            val first = requireNotNull(store.claimNext("relationship-a"))

            assertFalse(store.requeue(queued.id, "stale-offer"))
            assertTrue(store.requeue(queued.id, requireNotNull(first.offerId)))
            val second = requireNotNull(store.claimNext("relationship-a"))
            assertFalse(store.markTransferring(queued.id, requireNotNull(first.offerId), 4))
            assertTrue(store.markTransferring(queued.id, requireNotNull(second.offerId), 5))
            assertEquals(5L, store.entries().single().transferId)
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun sameManifestJobCannotBeQueuedForTwoRooms() {
        val root = Files.createTempDirectory("envoix-room-outbox-dedup").toFile()
        try {
            val store = RoomOutboxStore.forTesting(root.resolve("outbox.json")) { 1_000L }
            val first =
                store.enqueue(
                    relationshipId = "relationship-a",
                    jobId = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                    rootNames = listOf("first"),
                    itemCount = 1,
                    directoryCount = 0,
                    totalBytes = 2,
                )
            val duplicate =
                store.enqueue(
                    relationshipId = "relationship-a",
                    jobId = first.jobId,
                    rootNames = listOf("different projection"),
                    itemCount = 9,
                    directoryCount = 3,
                    totalBytes = 99,
                )

            assertEquals(first.id, duplicate.id)
            assertEquals(first.relationshipId, duplicate.relationshipId)
            assertEquals(first.jobId, duplicate.jobId)
            assertEquals(first.rootNames, duplicate.rootNames)
            assertEquals(first.itemCount, duplicate.itemCount)
            assertEquals(first.directoryCount, duplicate.directoryCount)
            assertEquals(first.totalBytes, duplicate.totalBytes)
            assertEquals(first.state, duplicate.state)
            assertEquals(first.createdAtEpochMs, duplicate.createdAtEpochMs)
            assertEquals(first.updatedAtEpochMs, duplicate.updatedAtEpochMs)
            assertEquals(1, store.entries().size)
            val secondOwner =
                runCatching {
                    store.enqueue(
                        relationshipId = "relationship-b",
                        jobId = first.jobId,
                        rootNames = listOf("first"),
                        itemCount = 1,
                        directoryCount = 0,
                        totalBytes = 2,
                    )
                }
            assertTrue(secondOwner.isFailure)
            assertEquals(1, store.entries().size)
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun relationshipCleanupIsAllOrNothingWhileAnyEntryIsActive() {
        val root = Files.createTempDirectory("envoix-room-outbox-cleanup").toFile()
        try {
            val store = RoomOutboxStore.forTesting(root.resolve("outbox.json")) { 1_000L }
            val active =
                store.enqueue(
                    relationshipId = "relationship-a",
                    jobId = "cccccccccccccccccccccccccccccccc",
                    rootNames = listOf("active"),
                    itemCount = 1,
                    directoryCount = 0,
                    totalBytes = 3,
                )
            val queued =
                store.enqueue(
                    relationshipId = "relationship-a",
                    jobId = "dddddddddddddddddddddddddddddddd",
                    rootNames = listOf("queued"),
                    itemCount = 1,
                    directoryCount = 0,
                    totalBytes = 4,
                )
            requireNotNull(store.claimNext("relationship-a"))

            val released = mutableSetOf<String>()

            fun removeRoom() =
                store.removeAllInactive("relationship-a") { entries ->
                    entries.mapTo(released, RoomOutboxEntry::id)
                }

            assertTrue(runCatching { removeRoom() }.isFailure)
            assertTrue(released.isEmpty())
            assertEquals(2, store.entries("relationship-a").size)

            assertTrue(store.requeue(active.id, requireNotNull(store.entries().first { it.id == active.id }.offerId)))
            assertTrue(store.markNeedsAttention(queued.id, "review"))
            val interrupted =
                runCatching {
                    store.removeAllInactive("relationship-a") { error("Storage unavailable") }
                }
            assertTrue(interrupted.isFailure)
            assertEquals(2, store.entries("relationship-a").size)
            assertEquals(2, removeRoom().size)
            assertEquals(setOf(active.id, queued.id), released)
            assertTrue(store.entries("relationship-a").isEmpty())
        } finally {
            root.deleteRecursively()
        }
    }
}

package dev.envoix.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class RoomOutboxExpiryTest {
    private val queued =
        RoomOutboxEntry(
            id = "entry",
            relationshipId = "room",
            jobId = "a".repeat(32),
            rootNames = listOf("report"),
            itemCount = 1,
            directoryCount = 0,
            totalBytes = 1,
            state = RoomOutboxState.Queued,
            offerId = null,
            transferId = null,
            lastError = null,
            createdAtEpochMs = 1_000L,
            updatedAtEpochMs = 1_000L,
        )

    @Test
    fun lifetimeStartsAtCreationAndIsNotExtendedByRetry() {
        val deadline = queued.createdAtEpochMs + 604_800_000L
        val failed = queued.copy(state = RoomOutboxState.NeedsAttention, updatedAtEpochMs = deadline - 1)
        val retried = failed.copy(state = RoomOutboxState.Queued)
        for (entry in listOf(queued, failed, retried)) {
            assertEquals(1L, entry.millisecondsUntilExpiry(deadline - 1))
            assertEquals(0L, entry.millisecondsUntilExpiry(deadline))
            assertEquals(0L, entry.millisecondsUntilExpiry(Long.MAX_VALUE))
        }
    }

    @Test
    fun clockChangesDoNotScheduleNegativeOrUnboundedDelays() {
        assertEquals(604_800_000L, queued.millisecondsUntilExpiry(Long.MIN_VALUE))
        val ancient = queued.copy(createdAtEpochMs = Long.MIN_VALUE)
        assertNull(ancient.expiryEpochMs)
        assertNull(queued.copy(createdAtEpochMs = Long.MAX_VALUE).expiryEpochMs)
    }

    @Test
    fun preparingOfferingAndTransferringSkipExpiry() {
        val busy = listOf(RoomOutboxState.Preparing, RoomOutboxState.Offering, RoomOutboxState.Transferring)
        for (state in busy) {
            assertNull(queued.copy(state = state).millisecondsUntilExpiry(Long.MAX_VALUE))
        }
    }
}

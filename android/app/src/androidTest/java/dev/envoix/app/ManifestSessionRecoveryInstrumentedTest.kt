package dev.envoix.app

import android.content.ComponentName
import android.content.ContextWrapper
import android.content.Intent
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.nio.file.Files

@RunWith(AndroidJUnit4::class)
class ManifestSessionRecoveryInstrumentedTest {
    @Test
    fun noServiceForEmptyUnreadableOrProcessOnlySessions() =
        isolated { context, id ->
            TransferService.restoreAll(context)
            context.index.writeText("invalid")
            TransferService.restoreAll(context)
            assertEquals("invalid", context.index.readText())
            assertTrue(runCatching { TransferService.restorableJobIds(context) }.isFailure)
            context.record(id, restorable = false)
            TransferService.restoreAll(context)
            assertTrue(TransferService.restorableJobIds(context).isEmpty())
            assertTrue(TransferRepository.transfers.value.none { it.id == id })
            assertEquals(0, context.starts)
        }

    @Test
    fun pausedLegacyJobIsVisibleWithoutAWorkerAndRotationKeepsLiveProgress() =
        isolated { context, id ->
            context.record(id, hold = "paused")
            TransferService.restoreAll(context)
            val paused = TransferRepository.transfers.value.single { it.id == id }
            assertEquals(Status.Paused, paused.status)
            assertEquals(context.job, paused.jobId)
            assertNull(paused.qrPayload)
            assertEquals(listOf(context.job), TransferService.restorableJobIds(context))

            TransferRepository.update(id) { it.copy(status = Status.Transferring, bytes = 123L) }
            context.record(id)
            TransferService.restoreAll(context)
            val live = TransferRepository.transfers.value.single { it.id == id }
            assertEquals(Status.Transferring, live.status)
            assertEquals(123L, live.bytes)
            assertEquals(0, context.starts)

            TransferRepository.remove(id)
            TransferService.restoreAll(context)
            assertEquals(1, context.starts)
        }

    @Test
    fun invalidRecoveryStateProtectsTheIndexAndDoesNotStartNetworkWork() =
        isolated { context, id ->
            context.record(id, hold = "unknown")
            val original = context.index.readText()
            TransferService.restoreAll(context)
            assertEquals(0, context.starts)
            assertEquals(original, context.index.readText())
            assertTrue(runCatching { TransferService.restorableJobIds(context) }.isFailure)
            assertFalse(TransferRepository.transfers.value.any { it.id == id })
        }

    @Test
    fun sendReportsItsFirstTerminalResultEvenWhenHistoryIsImmediatelyDismissed() =
        isolated { context, _ ->
            val results = mutableListOf<Transfer>()
            val immediate =
                object : ContextWrapper(context) {
                    override fun startForegroundService(service: Intent): ComponentName? {
                        val send = TransferRepository.transfers.value.single { it.jobId == context.job }
                        val id = send.id
                        TransferRepository.update(id) { it.copy(status = Status.Delivered) }
                        TransferRepository.update(id) { it.copy(error = "late update") }
                        TransferRepository.remove(id)
                        return service.component
                    }
                }
            val id =
                TransferService.startSend(
                    immediate,
                    "fixture",
                    "127.0.0.1:1",
                    "",
                    context.job,
                    qrPayload = null,
                    rememberLabel = null,
                    rememberedRelationshipId = null,
                    invitationCreator = true,
                    onTerminal = { results.add(it) },
                )
            assertEquals(id, results.single().id)
            assertEquals(Status.Delivered, results.single().status)
            assertNull(results.single().error)
            assertTrue(TransferRepository.transfers.value.none { it.id == id })
        }

    @Test
    fun rejectedOutboxClaimPublishesNoCardAndStartsNoService() =
        isolated { context, _ ->
            var reserved: Long? = null
            var notified = false
            val failure = IllegalStateException("Queue write failed")
            val result =
                runCatching {
                    TransferService.startSend(
                        context,
                        "fixture",
                        "127.0.0.1:1",
                        "",
                        context.job,
                        qrPayload = null,
                        rememberLabel = null,
                        rememberedRelationshipId = null,
                        invitationCreator = true,
                        beforeStart = { id ->
                            reserved = id
                            assertFalse(Thread.holdsLock(TransferRepository))
                            assertTrue(TransferRepository.transfers.value.none { it.id == id })
                            throw failure
                        },
                        onTerminal = { notified = true },
                    )
                }
            assertEquals(failure, result.exceptionOrNull())
            assertTrue(reserved != null)
            assertFalse(notified)
            assertEquals(0, context.starts)
            assertTrue(TransferRepository.transfers.value.none { it.id == reserved })
        }

    private fun isolated(test: (RecordingContext, Long) -> Unit) {
        val root = Files.createTempDirectory("envoix-session-restore").toFile()
        val id = TransferRepository.create(Direction.Send, "fixture")
        TransferRepository.remove(id)
        try {
            test(RecordingContext(root), id)
        } finally {
            TransferRepository.remove(id)
            root.deleteRecursively()
        }
    }

    private class RecordingContext(
        private val root: File,
    ) : ContextWrapper(InstrumentationRegistry.getInstrumentation().targetContext) {
        val job = "a".repeat(32)
        val index = root.resolve("manifest-v2/android-sessions.json").also { it.parentFile?.mkdirs() }
        var starts = 0

        override fun getFilesDir(): File = root

        override fun startForegroundService(service: Intent): ComponentName? = startService(service)

        override fun startService(service: Intent): ComponentName? {
            assertEquals(TransferService::class.java.name, service.component?.className)
            starts++
            return service.component
        }

        fun record(
            id: Long,
            hold: String? = null,
            restorable: Boolean = true,
        ) {
            val spec =
                JSONObject()
                    .put("id", id)
                    .put("direction", "send")
                    .put("room", "fixture")
                    .put("broker", "")
                    .put("job_id", job)
                    .put("use_room", true)
                    .put("use_mdns", false)
                    .put("hold_state", hold)
                    .put("qr", JSONObject.NULL)
                    .put("restorable", restorable)
            index.writeText(JSONArray().put(spec).toString())
        }
    }
}

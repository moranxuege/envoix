package dev.envoix.app

import android.content.ContextWrapper
import android.net.Uri
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import dev.envoix.app.ffi.FfiCompressionPolicyV2
import dev.envoix.app.ffi.FfiDestinationCommitRequestV2
import dev.envoix.app.ffi.FfiDestinationCommitRootV2
import dev.envoix.app.ffi.FfiDestinationPlanRequestV2
import dev.envoix.app.ffi.FfiDestinationRootRequestV2
import dev.envoix.app.ffi.FfiManifestEntryKindV2
import dev.envoix.app.ffi.FfiManifestV2Cancellation
import dev.envoix.app.ffi.FfiManifestV2DestinationException
import dev.envoix.app.ffi.FfiPlatformManifestV2Completion
import dev.envoix.app.ffi.FfiPlatformReceiveDestinationV2
import dev.envoix.app.ffi.FfiTransferJobV2
import dev.envoix.app.ffi.createTransferJobV2
import dev.envoix.app.ffi.receiveTransferOfferV2OverNativeTransport
import dev.envoix.app.ffi.sendTransferJobV2OverNativeTransport
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONObject
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.net.InetAddress
import java.net.ServerSocket
import java.net.Socket
import java.nio.file.Files
import java.util.UUID

private const val TEST_FOLDER = "EnvoixTest"

@RunWith(AndroidJUnit4::class)
class DestinationReceiptInstrumentedTest {
    private class ReceiptContext(
        private val root: File,
    ) : ContextWrapper(InstrumentationRegistry.getInstrumentation().targetContext) {
        override fun getFilesDir(): File = root

        fun writer() = ManifestV2DestinationWriter(this) { Settings(saveFolder = TEST_FOLDER) }
    }

    @Test
    fun interruptedPublicationNeverDeletesAnEditedPublicDownload() = interruptedDownload(pending = false)

    @Test
    fun incompletePendingDownloadCanStillBeReplacedAndPublished() = interruptedDownload(pending = true)

    private fun interruptedDownload(pending: Boolean) {
        val base = Files.createTempDirectory("envoix-interrupted").toFile().canonicalFile
        val context = ReceiptContext(base)
        val job = UUID.randomUUID().toString().replace("-", "")
        val name = "envoix-$job.txt"
        val kind = FfiManifestEntryKindV2.FILE
        val writer = context.writer()
        val published = mutableSetOf<Uri>()
        try {
            val request =
                FfiDestinationPlanRequestV2(
                    jobId = job,
                    generation = 1u,
                    reservedNames = emptyList(),
                    roots = listOf(FfiDestinationRootRequestV2(rootId = 0u, requestedName = name, kind = kind)),
                )
            val planned = writer.plan(request).roots.single()
            val source = File(base, planned.plannedName).apply { writeText("original") }
            val item = FfiDestinationCommitRootV2(rootId = 0u, localPath = source.path, plannedName = source.name, kind = kind)
            val commit = FfiDestinationCommitRequestV2(jobId = job, generation = 1u, roots = listOf(item))
            val uri =
                if (pending) {
                    requireNotNull(MediaStoreSaver.reserveDownloadExact(context, source.name, TEST_FOLDER)).uri
                } else {
                    val saved = writer.saveWithDestination(commit)
                    val root = saved.reply.roots.single()
                    Uri.parse(root.uri)
                }
            published.add(uri)

            // The app stopped before persisting the final receipt. The same journal can
            // describe either an incomplete private row or a file the user already edited.
            val journal = File(base, "manifest-v2/destination-save/$job-1.json")
            val state = JSONObject(journal.readText()).put("state", "saving")
            val root = state.getJSONArray("roots").getJSONObject(0)
            root.put("state", "copying")
            root.put("media_store_pending", true)
            root.put("uri", uri.toString())
            root.remove("final_name")
            journal.writeText(state.toString())
            requireNotNull(context.contentResolver.openOutputStream(uri, "wt")).use { it.write("edited".toByteArray()) }
            assertTrue(!MediaStoreSaver.discardPendingDownload(context, uri, "different.txt", TEST_FOLDER))
            assertTrue(!MediaStoreSaver.discardPendingDownload(context, uri, source.name, "different"))

            val retry = runCatching { writer.saveWithDestination(commit) }
            retry.getOrNull()?.let { receipt ->
                receipt.reply.roots.forEach { published.add(Uri.parse(it.uri)) }
            }
            if (pending) {
                val recovered = retry.getOrThrow()
                val saved = recovered.reply.roots.single()
                assertEquals(source.name, saved.finalName)
                val input = requireNotNull(context.contentResolver.openInputStream(Uri.parse(saved.uri)))
                assertEquals("original", input.bufferedReader().use { it.readText() })
                assertEquals("committed", JSONObject(journal.readText()).getString("state"))
            } else {
                assertTrue("A modified public row must survive a retry", retry.isFailure)
                val input = requireNotNull(context.contentResolver.openInputStream(uri))
                assertEquals("edited", input.bufferedReader().use { it.readText() })
                assertEquals(state.toString(), journal.readText())
            }
            assertEquals("original", source.readText())
        } finally {
            published.forEach { MediaStoreSaver.delete(context, it) }
            base.deleteRecursively()
        }
    }

    @Test
    fun nativeLoopbackPublishesOnceAndReplaysTheSameProofWithoutPrivatePayloads() =
        runBlocking(Dispatchers.IO) {
            val base = Files.createTempDirectory("envoix-loopback").toFile().canonicalFile
            val context = ReceiptContext(base)
            val published = mutableSetOf<Uri>()
            try {
                val name = "envoix-${UUID.randomUUID()}.txt"
                val files =
                    listOf(4 * 1024 * 1024 + 13, 271).mapIndexed { index, length ->
                        val parent = base.resolve("sender-$index").apply { mkdirs() }
                        parent.resolve(name).apply { writeBytes(ByteArray(length) { (it + index).toByte() }) }
                    }
                val jobs = base.resolve("jobs").apply { mkdirs() }
                val target = base.resolve("verified").apply { mkdirs() }
                createTransferJobV2(jobs.path, FfiCompressionPolicyV2.SMART).use { job ->
                    job.addLocalPaths(files.map { it.path })
                    val seal = job.sealForSend()
                    var first: FfiPlatformManifestV2Completion? = null
                    repeat(2) {
                        val result = withTimeout(30_000L) { loopback(context, job, target) }
                        val output = result.savedRoots.map { Uri.parse(it.uri) }
                        published.addAll(output)
                        assertEquals(seal.jobId, result.transfer.jobId)
                        assertEquals(files.size, output.distinct().size)
                        assertEquals(
                            files.size,
                            result.savedRoots
                                .map { it.finalName }
                                .toSet()
                                .size,
                        )
                        for ((source, uri) in files.zip(output)) {
                            val input = requireNotNull(context.contentResolver.openInputStream(uri))
                            assertArrayEquals(source.readBytes(), input.use { it.readBytes() })
                        }
                        val prior = first
                        if (prior == null) {
                            first = result
                        } else {
                            assertEquals(prior.savedRoots, result.savedRoots)
                            assertArrayEquals(prior.transfer.deliveryProofDigest, result.transfer.deliveryProofDigest)
                        }
                        for (root in result.savedRoots) {
                            assertTrue("Delivered download still has a private copy", !target.resolve(root.finalName).exists())
                        }
                    }
                }
            } finally {
                published.forEach { MediaStoreSaver.delete(context, it) }
                base.deleteRecursively()
            }
        }

    private suspend fun loopback(
        context: ReceiptContext,
        job: FfiTransferJobV2,
        target: File,
    ): FfiPlatformManifestV2Completion =
        coroutineScope {
            val address = InetAddress.getLoopbackAddress()
            val server = ServerSocket(0, 1, address)
            val outgoing = AndroidWifiAwareSocketTransport(Socket(address, server.localPort))
            val incoming = server.use { AndroidWifiAwareSocketTransport(it.accept()) }
            val token = UUID.randomUUID().toString()
            val cancel = FfiManifestV2Cancellation()
            val observer = UniFfiManifestV2Observer(LoopbackObserver)
            try {
                val sender =
                    async {
                        sendTransferJobV2OverNativeTransport(
                            job,
                            token,
                            context.filesDir.resolve("sender-state").path,
                            outgoing,
                            cancel,
                            observer,
                        )
                    }
                val pending =
                    receiveTransferOfferV2OverNativeTransport(
                        token,
                        context.filesDir.resolve("receiver-state").path,
                        incoming,
                        cancel,
                        observer,
                    )
                val copies = VerifiedReceiveCopies(target)
                val result =
                    pending.use {
                        it.receiveWithPlatformDestination(
                            FfiPlatformReceiveDestinationV2(target.path, target.usableSpace.toULong(), true),
                            AndroidManifestV2PlatformDestination(context.writer(), { true }, {}, copies),
                            observer,
                        )
                    }
                copies.release()
                val sent = sender.await()
                assertArrayEquals(sent.transfer.deliveryProofDigest, result.transfer.deliveryProofDigest)
                result
            } finally {
                outgoing.close()
                incoming.close()
                cancel.close()
            }
        }

    private object LoopbackObserver : ManifestV2SessionObserver {
        override fun onStarted(
            itemCount: Long,
            totalBytes: Long,
        ) = Unit

        override fun onPhase(status: Status) = Unit

        override fun onProgress(
            transferred: Long,
            total: Long,
        ) = Unit

        override fun onFailure(failure: ManifestV2SessionFailure) = Unit

        override fun onConnectionPath(path: ConnectionPathKind) = Unit

        override fun onStageTiming(timing: TransferStageTiming) = Unit

        override fun onDiagnostic(message: String) = Unit
    }

    @Test
    fun cleanupRemovesOnlyRecordedUnchangedVersionsInThePrivateWorkspace() {
        val root = Files.createTempDirectory("envoix-verified-copies").toFile().canonicalFile
        try {
            val privateTarget = File(root, "private").apply { mkdirs() }
            val album = File(privateTarget, "album").apply { mkdirs() }
            val kept = File(album, "edited").apply { writeText("original") }
            val replaced = File(album, "replaced").apply { writeText("original") }
            val unchanged = File(album, "saved").apply { writeText("saved") }
            val empty = File(album, "empty").apply { mkdirs() }
            val receipt = File(root, "receiver-delivery").apply { writeText("receipt") }
            val copies = VerifiedReceiveCopies(privateTarget)
            listOf(album, empty, kept, replaced, unchanged).forEach(copies::record)
            assertTrue(runCatching { copies.record(receipt) }.isFailure)
            val linked = File(album, "linked")
            Files.createSymbolicLink(linked.toPath(), receipt.toPath())
            assertTrue(runCatching { copies.record(linked) }.isFailure)
            val unlisted = File(album, "new").apply { writeText("unlisted") }
            kept.writeText("modified")
            val replacement = File(album, "temp").apply { writeText("original") }
            assertTrue(replacement.renameTo(replaced))

            val moved = File(privateTarget, "moved").apply { mkdirs() }
            val before = File(moved, "item").apply { writeText("private") }
            copies.record(moved)
            copies.record(before)
            val outside = File(root, "outside")
            assertTrue(moved.renameTo(outside))
            Files.createSymbolicLink(moved.toPath(), outside.toPath())
            assertTrue(runCatching { copies.record(before) }.isFailure)
            copies.release()
            copies.release()

            assertTrue(!unchanged.exists())
            assertTrue(!empty.exists())
            assertEquals("modified", kept.readText())
            assertEquals("original", replaced.readText())
            assertEquals("unlisted", unlisted.readText())
            assertEquals("receipt", receipt.readText())
            assertEquals("receipt", linked.readText())
            assertTrue(Files.isSymbolicLink(linked.toPath()))
            Files.delete(linked.toPath())
            assertTrue(Files.isSymbolicLink(moved.toPath()))
            assertEquals("private", File(outside, "item").readText())
            Files.delete(moved.toPath())
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun reconnectReadsCommittedUrisWithoutStagingOrAnotherPublish() =
        runBlocking {
            val base = Files.createTempDirectory("envoix-receipt").toFile().canonicalFile
            val context = ReceiptContext(base)
            val job = UUID.randomUUID().toString().replace("-", "")
            val name = "envoix-$job.txt"
            val kind = FfiManifestEntryKindV2.FILE
            val request =
                FfiDestinationPlanRequestV2(
                    jobId = job,
                    generation = 1u,
                    reservedNames = emptyList(),
                    roots = listOf(FfiDestinationRootRequestV2(rootId = 0u, requestedName = name, kind = kind)),
                )
            val lookup = FfiDestinationCommitRequestV2(jobId = job, generation = 1u, roots = emptyList())
            val journal = File(base, "manifest-v2/destination-save/$job-1.json")
            val labels = mutableListOf<String>()

            fun adapter(copies: VerifiedReceiveCopies? = null) =
                AndroidManifestV2PlatformDestination(
                    writer = context.writer(),
                    copies = copies,
                    isActive = { true },
                    onCommitted = { labels.add(it) },
                )

            var published: Uri? = null
            try {
                val privateTarget = File(base, "verified").apply { mkdirs() }
                val copies = VerifiedReceiveCopies(privateTarget)
                val first = adapter(copies)
                val plan = first.plan(request)
                val originalPlan = journal.readBytes()
                val beforeSave = runCatching { first.commit(lookup) }
                assertTrue(beforeSave.exceptionOrNull() is FfiManifestV2DestinationException.Operation)
                assertArrayEquals(originalPlan, journal.readBytes())
                val source = File(privateTarget, plan.roots.single().plannedName).apply { writeText("verified") }
                val item = FfiDestinationCommitRootV2(rootId = 0u, localPath = source.path, plannedName = source.name, kind = kind)
                val saved = first.commit(lookup.copy(roots = listOf(item)))
                val uri = Uri.parse(saved.roots.single().uri)
                published = uri
                val receipt = journal.readBytes()
                assertEquals("verified", source.readText())
                copies.release()
                assertTrue(!source.exists())

                val reconnect = adapter()
                assertEquals(plan, reconnect.plan(request))
                assertTrue(runCatching { reconnect.commit(lookup.copy(generation = 2u)) }.isFailure)
                assertEquals(saved, reconnect.commit(lookup))
                assertEquals(saved, reconnect.commit(lookup))
                assertArrayEquals(receipt, journal.readBytes())
                val input = requireNotNull(context.contentResolver.openInputStream(uri))
                assertEquals("verified", input.bufferedReader().use { it.readText() })
                assertEquals(3, labels.size)
                assertEquals(1, labels.toSet().size)

                val invalid = JSONObject(receipt.decodeToString())
                invalid.getJSONArray("roots").getJSONObject(0).put("uri", "file:///private")
                journal.writeText(invalid.toString())
                assertTrue(runCatching { reconnect.commit(lookup) }.isFailure)
                assertEquals(invalid.toString(), journal.readText())
                assertTrue(journal.delete())
                assertTrue(runCatching { reconnect.commit(lookup) }.isFailure)
                assertTrue(!journal.exists())
            } finally {
                published?.let { MediaStoreSaver.delete(context, it) }
                base.deleteRecursively()
            }
        }
}

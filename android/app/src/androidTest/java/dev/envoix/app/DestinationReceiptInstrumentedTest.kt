package dev.envoix.app

import android.content.ContextWrapper
import android.net.Uri
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import dev.envoix.app.ffi.FfiDestinationCommitRequestV2
import dev.envoix.app.ffi.FfiDestinationCommitRootV2
import dev.envoix.app.ffi.FfiDestinationPlanRequestV2
import dev.envoix.app.ffi.FfiDestinationRootRequestV2
import dev.envoix.app.ffi.FfiManifestEntryKindV2
import dev.envoix.app.ffi.FfiManifestV2DestinationException
import kotlinx.coroutines.runBlocking
import org.json.JSONObject
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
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
    fun reconnectReadsCommittedUrisWithoutStagingOrAnotherPublish() =
        runBlocking {
            val base = Files.createTempDirectory("envoix-receipt").toFile()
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

            fun adapter() =
                AndroidManifestV2PlatformDestination(
                    writer = context.writer(),
                    isActive = { true },
                    onCommitted = { labels.add(it) },
                )

            var published: Uri? = null
            try {
                val first = adapter()
                val plan = first.plan(request)
                val originalPlan = journal.readBytes()
                val beforeSave = runCatching { first.commit(lookup) }
                assertTrue(beforeSave.exceptionOrNull() is FfiManifestV2DestinationException.Operation)
                assertArrayEquals(originalPlan, journal.readBytes())
                val source = File(base, plan.roots.single().plannedName).apply { writeText("verified") }
                val item = FfiDestinationCommitRootV2(rootId = 0u, localPath = source.path, plannedName = source.name, kind = kind)
                val saved = first.commit(lookup.copy(roots = listOf(item)))
                val uri = Uri.parse(saved.roots.single().uri)
                published = uri
                val receipt = journal.readBytes()
                assertTrue(source.delete())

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

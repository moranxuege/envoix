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

@RunWith(AndroidJUnit4::class)
class DestinationReceiptInstrumentedTest {
    @Test
    fun reconnectReadsCommittedUrisWithoutStagingOrAnotherPublish() =
        runBlocking {
            val base = Files.createTempDirectory("envoix-receipt").toFile()
            val context =
                object : ContextWrapper(InstrumentationRegistry.getInstrumentation().targetContext) {
                    override fun getFilesDir(): File = base
                }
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
                    writer = ManifestV2DestinationWriter(context),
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

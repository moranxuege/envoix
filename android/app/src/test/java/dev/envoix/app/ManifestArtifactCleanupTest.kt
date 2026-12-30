package dev.envoix.app

import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.file.Files

class ManifestArtifactCleanupTest {
    @Test
    fun removingAReceivedJobLeavesTheLocalSendOfTheSameNameIntact() {
        val root = Files.createTempDirectory("envoix-artifact-cleanup").toFile()
        val jobId = "0123456789abcdef0123456789abcdef"
        val otherJobId = "fedcba9876543210fedcba9876543210"
        try {
            val owned =
                listOf(
                    root.resolve("manifest-v2/source-staging/$jobId/source"),
                    root.resolve("manifest-v2/jobs/.envoix-staging/$jobId/source"),
                    root.resolve("manifest-v2/jobs/job-$jobId.json"),
                    root.resolve("manifest-v2/jobs/.job-$jobId.tmp"),
                    root.resolve("manifest-v2/destination-save/$jobId-0.json"),
                    root.resolve("manifest-v2/destination-save/$jobId-2.json.tmp"),
                )
            val unrelated =
                listOf(
                    root.resolve("manifest-v2/jobs/job-$otherJobId.json"),
                    root.resolve("manifest-v2/destination-save/$otherJobId-0.json"),
                )
            (owned + unrelated).forEach { file ->
                requireNotNull(file.parentFile).mkdirs()
                file.writeText("test")
            }

            deleteManifestDestinationReceipts(root, jobId)
            owned.take(4).forEach { assertTrue(it.isFile) }
            owned.drop(4).forEach { assertFalse(it.exists()) }
            assertTrue(ManifestSourceCache.discard(root, jobId))

            owned.forEach { assertFalse("owned artifact remained: $it", it.exists()) }
            unrelated.forEach { assertTrue("unrelated artifact was deleted: $it", it.exists()) }
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun malformedJobIdCannotEscapeTheManifestDirectory() {
        val root = Files.createTempDirectory("envoix-artifact-cleanup-invalid").toFile()
        val sentinel = root.resolve("sentinel").apply { writeText("keep") }
        try {
            deleteManifestDestinationReceipts(root, "../../sentinel")
            assertFalse(ManifestSourceCache.discard(root, "../../sentinel"))
            assertTrue(sentinel.exists())
        } finally {
            root.deleteRecursively()
        }
    }

    @Test
    fun coldLaunchReclaimsOnlyAbandonedPrivateSources() =
        runBlocking {
            val root = Files.createTempDirectory("envoix-source-recovery").toFile()
            val manifest = root.resolve("manifest-v2")
            val original = root.resolve("private-test-original").apply { mkdirs() }
            val sentinel = original.resolve("keep").apply { writeText("keep") }
            val abandoned = "a".repeat(32)
            val queued = "b".repeat(32)
            val paused = "c".repeat(32)
            val fresh = "d".repeat(32)
            val alias = "e".repeat(32)

            fun staged(id: String) = manifest.resolve("source-staging/$id")

            fun record(id: String) = manifest.resolve("jobs/job-$id.json")

            fun prepare(id: String) {
                staged(id).mkdirs()
                staged(id).resolve("payload").writeText("payload")
                record(id).parentFile?.mkdirs()
                record(id).writeText("metadata")
            }

            try {
                val retained = listOf(queued, paused, "t".repeat(32), "F".repeat(32), "unmanaged")
                (retained + abandoned).forEach(::prepare)
                Files.createSymbolicLink(staged(alias).toPath(), original.toPath())
                Files.createSymbolicLink(staged(abandoned).resolve("alias").toPath(), original.toPath())
                record(alias).writeText("unrelated")
                val inbound = manifest.resolve("destination-save/$abandoned-0.json")
                inbound.parentFile?.mkdirs()
                inbound.writeText("receipt")
                val temporary = manifest.resolve("jobs/.job-$abandoned.tmp")
                temporary.writeText("interrupted")

                ManifestSourceCache.cleanAtLaunch(root) { error("owner index unavailable") }?.join()
                assertTrue(staged(abandoned).exists())
                assertTrue(record(abandoned).exists())
                val recovery =
                    ManifestSourceCache.cleanAtLaunch(root) {
                        // A picker can stage a new file after the startup scan.
                        prepare(fresh)
                        setOf(queued, paused)
                    }
                requireNotNull(recovery).join()
                assertFalse(staged(abandoned).exists())
                assertFalse(record(abandoned).exists())
                assertFalse(temporary.exists())
                assertTrue(inbound.exists())
                assertTrue(sentinel.exists())
                assertTrue(Files.isSymbolicLink(staged(alias).toPath()))
                assertTrue(record(alias).exists())
                (retained + fresh).forEach { id ->
                    assertTrue(staged(id).resolve("payload").exists())
                    assertTrue(record(id).exists())
                }
            } finally {
                Files.deleteIfExists(staged(alias).toPath())
                Files.deleteIfExists(staged(abandoned).resolve("alias").toPath())
                root.deleteRecursively()
            }
        }

    @Test
    fun linkedStagingParentIsNeverScannedOrCleaned() =
        runBlocking {
            val root = Files.createTempDirectory("envoix-staging-link").toFile()
            val manifest = root.resolve("manifest-v2").apply { mkdirs() }
            val alias = manifest.resolve("source-staging").toPath()
            val job = "a".repeat(32)
            val source = root.resolve("other/$job").apply { mkdirs() }.resolve("original")
            source.writeText("user file")
            try {
                Files.createSymbolicLink(alias, root.resolve("other").toPath())
                ManifestSourceCache.cleanAtLaunch(root) { emptySet() }?.join()
                assertFalse(ManifestSourceCache.discard(root, job))
                assertTrue(source.exists())
            } finally {
                Files.deleteIfExists(alias)
                root.deleteRecursively()
            }
        }

    @Test
    fun launchRecoversJobsInterruptedBeforeOrAfterStaging() =
        runBlocking {
            val root = Files.createTempDirectory("envoix-record-recovery").toFile()
            val jobs = root.resolve("manifest-v2/jobs").apply { mkdirs() }
            val id = "9".repeat(32)
            val queued = "5".repeat(32)
            val received = root.resolve("manifest-v2/destination-save/$id-0.json")
            val incomplete = jobs.resolve(".job-$id.tmp")
            val record = jobs.resolve("job-$id.json")
            val partial = jobs.resolve(".envoix-staging/$id/payload")
            val kept = jobs.resolve("job-$queued.json")
            val unknown = jobs.resolve("job-$id.json.bak")
            val fresh = jobs.resolve("job-${"3".repeat(32)}.json")
            try {
                for (path in listOf(received, incomplete, record, partial, kept, unknown)) {
                    path.parentFile?.mkdirs()
                    path.writeText("fixture")
                }
                ManifestSourceCache.cleanAtLaunch(root) { error("locked owner index") }?.join()
                assertTrue(record.isFile)
                assertTrue(partial.isFile)
                ManifestSourceCache
                    .cleanAtLaunch(root) {
                        fresh.writeText("new selection")
                        setOf(queued)
                    }?.join()
                for (path in listOf(kept, unknown, fresh, received)) assertTrue(path.name, path.isFile)
                for (path in listOf(record, incomplete, partial)) assertFalse(path.name, path.exists())
            } finally {
                root.deleteRecursively()
            }
        }

    @Test
    fun deletionNeverTraversesALinkedReceiptDirectoryOrMatchesUnrelatedSuffixes() {
        val root = Files.createTempDirectory("envoix-private-receipts").toFile()
        val manifest = root.resolve("manifest-v2").apply { mkdirs() }
        val link = manifest.resolve("destination-save")
        val originals = root.resolve("originals").apply { mkdirs() }
        val job = "a".repeat(32)
        val sentinel = originals.resolve("$job-0.json").apply { writeText("personal") }
        try {
            Files.createSymbolicLink(link.toPath(), originals.toPath())
            deleteManifestDestinationReceipts(root, job)
            assertTrue(sentinel.isFile)
            Files.delete(link.toPath())
            link.mkdir()
            val unknown = link.resolve("$job-not-a-generation.json").apply { writeText("keep") }
            val alias = link.resolve("$job-6.json")
            Files.createSymbolicLink(alias.toPath(), sentinel.toPath())
            deleteManifestDestinationReceipts(root, job)
            assertTrue(unknown.isFile)
            assertTrue(Files.isSymbolicLink(alias.toPath()))
        } finally {
            if (Files.isSymbolicLink(link.toPath())) Files.deleteIfExists(link.toPath())
            root.deleteRecursively()
        }
    }

    @Test
    fun activeSendsRetryOwnersAndTheOutboxKeepTheirOwnJobs() {
        val jobId = "a".repeat(32)
        val active = Transfer(1, Direction.Send, "room", jobId = jobId)
        val received = Transfer(2, Direction.Receive, "room", jobId = jobId)
        val retry = active.copy(status = Status.Failed, retryable = true)
        val done = active.copy(status = Status.Delivered)
        val canceled = active.copy(status = Status.Canceled)

        fun retained(
            vararg transfers: Transfer,
            queued: List<String> = emptyList(),
            sessions: List<String> = emptyList(),
        ) = jobId in ManifestSourceCache.retainedJobs(queued, sessions, transfers.toList())

        assertTrue(retained(active, done))
        assertTrue(retained(active.copy(status = Status.Paused)))
        assertTrue(retained(retry, canceled))
        assertTrue(retained(done, queued = listOf(jobId)))
        assertTrue(retained(sessions = listOf(jobId)))
        assertFalse(retained(done, canceled, received, retry.copy(retryable = false)))
    }

    @Test
    fun cancellationAndHistoryRemovalWaitForTheLastNativeReader() =
        runBlocking {
            val root = Files.createTempDirectory("envoix-canceled-readers").toFile()
            val jobId = "3".repeat(32)
            val source = root.resolve("manifest-v2/source-staging/$jobId/payload")
            val receipt = root.resolve("manifest-v2/destination-save/$jobId-1.json")
            val first = Job()
            val second = Job()
            val released = mutableListOf<String>()
            try {
                for (file in listOf(source, receipt)) {
                    file.parentFile?.mkdirs()
                    file.writeText("fixture")
                }
                ManifestAttempts.track(first, 1, jobId, released::add)
                ManifestAttempts.track(second, 2, jobId, released::add)
                val removal = async(start = CoroutineStart.UNDISPATCHED) { ManifestAttempts.awaitRelease(1) }
                assertFalse(removal.isCompleted)
                assertFalse(ManifestSourceCache.discard(root, jobId))
                first.cancel()
                removal.await()
                assertTrue(released.isEmpty())
                assertFalse(ManifestSourceCache.discard(root, jobId))
                assertTrue(source.isFile)
                second.complete()
                assertEquals(listOf(jobId), released)
                assertTrue(ManifestSourceCache.discard(root, jobId))
                assertFalse(source.exists())
                assertTrue(receipt.isFile)
            } finally {
                first.cancel()
                second.cancel()
                root.deleteRecursively()
            }
        }

    @Test
    fun workspaceRemovalDoesNotTraverseLinkedParentsOrChildren() {
        val root = Files.createTempDirectory("envoix-workspace-alias").toFile()
        val workspace = root.resolve("manifest-v2/receiver")
        val original = root.resolve("original").apply { mkdirs() }
        val sentinel = original.resolve("7/payload")
        val alias = workspace.resolve("7")
        try {
            workspace.parentFile?.mkdirs()
            sentinel.parentFile?.mkdirs()
            sentinel.writeText("original")
            Files.createSymbolicLink(workspace.toPath(), original.toPath())
            deleteManifestWorkspace(root, 7)
            assertTrue(sentinel.isFile)
            Files.delete(workspace.toPath())
            workspace.mkdir()
            Files.createSymbolicLink(alias.toPath(), original.toPath())
            deleteManifestWorkspace(root, 7)
            assertTrue(Files.isSymbolicLink(alias.toPath()))
            Files.delete(alias.toPath())
            alias.mkdir()
            Files.createSymbolicLink(alias.resolve("nested").toPath(), original.toPath())
            deleteManifestWorkspace(root, 7)
            assertTrue(sentinel.isFile)
            assertFalse(alias.exists())
        } finally {
            if (Files.isSymbolicLink(workspace.toPath())) Files.deleteIfExists(workspace.toPath())
            root.deleteRecursively()
        }
    }
}

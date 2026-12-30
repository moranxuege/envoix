package dev.envoix.app

import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.nio.file.Files

class ManifestArtifactCleanupTest {
    @Test
    fun removesExactPrivateJobArtifactsAndEveryGenerationJournal() {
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

            deleteManifestJobArtifacts(root, jobId)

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
            deleteManifestJobArtifacts(root, "../../sentinel")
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
                deleteManifestJobArtifacts(root, job)
                assertTrue(source.exists())
            } finally {
                Files.deleteIfExists(alias)
                root.deleteRecursively()
            }
        }

    @Test
    fun sharedRetryJobIsRetainedUntilEveryOwnerReleasesIt() {
        val jobId = "0123456789abcdef0123456789abcdef"

        assertTrue(
            manifestJobHasRemainingOwner(
                jobId,
                otherTransferJobIds = listOf(null, jobId),
                roomOutboxJobIds = emptyList(),
            ),
        )
        assertTrue(
            manifestJobHasRemainingOwner(
                jobId,
                otherTransferJobIds = emptyList(),
                roomOutboxJobIds = listOf(jobId),
            ),
        )
        assertFalse(
            manifestJobHasRemainingOwner(
                jobId,
                otherTransferJobIds = listOf(null, "fedcba9876543210fedcba9876543210"),
                roomOutboxJobIds = emptyList(),
            ),
        )
    }
}

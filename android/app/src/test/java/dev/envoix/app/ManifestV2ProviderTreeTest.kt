package dev.envoix.app

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder
import java.io.File
import java.io.IOException
import java.io.InputStream

class ManifestV2ProviderTreeTest {
    @get:Rule
    val staging = TemporaryFolder()

    @Test
    fun duplicateAndEquivalentNamesNeverOverwriteSiblings() =
        runTest {
            val target = staging.newFolder()
            val opened = mutableListOf<String>()
            val issues =
                stageProviderTree(
                    "root",
                    target,
                    children = { _, _ ->
                        listOf(
                            child("first", "résumé"),
                            child("second", "re\u0301sume\u0301"),
                            child("folder", "shared", true),
                            child("file", "shared"),
                            child("good", "report"),
                        )
                    },
                    openFile = { id ->
                        opened += id
                        id.byteInputStream()
                    },
                )
            assertEquals(listOf("good"), opened)
            assertEquals(listOf("report"), target.list()?.toList())
            assertEquals("good", File(target, "report").readText())
            assertEquals(listOf(listOf("résumé"), listOf("shared")), issues.map { it.relativeComponents })
            assertTrue(issues.all { it.kind == ManifestV2ProviderIssueKind.InvalidName })
        }

    @Test
    fun cyclesStopAtAncestorsAndMissingSubtreesRequireDecisions() =
        runTest {
            val target = staging.newFolder()
            val queries = mutableListOf<String>()
            val issues =
                stageProviderTree(
                    "root",
                    target,
                    children = { id, _ ->
                        queries += id
                        when (id) {
                            "root" -> listOf(child("a", "a", true), child("b", "b", true))
                            "a" -> listOf(child("root", "loop", true), child("ok", "ok"))
                            else -> throw SecurityException()
                        }
                    },
                    openFile = { it.byteInputStream() },
                )
            assertEquals(listOf("root", "a", "b"), queries)
            assertEquals("ok", File(target, "a/ok").readText())
            assertFalse(File(target, "a/loop").exists())
            assertEquals(
                listOf(
                    ManifestV2ProviderIssue(listOf("a", "loop"), ManifestV2ProviderIssueKind.Unavailable),
                    ManifestV2ProviderIssue(listOf("b"), ManifestV2ProviderIssueKind.PermissionDenied),
                ),
                issues,
            )
        }

    @Test
    fun invalidNamesAndIncompleteReadsNeverReachInventory() =
        runTest {
            val target = staging.newFolder()
            val issues =
                stageProviderTree(
                    "root",
                    target,
                    children = { _, _ ->
                        listOf(
                            child("escape", "../outside"),
                            child("empty", ""),
                            child("control", "bad\nname"),
                            child("long", "界".repeat(86)),
                            child("short", "short").copy(size = 9),
                            child("broken", "broken"),
                            child("ok", "ok").copy(size = 2),
                        )
                    },
                    openFile = {
                        if (it == "broken") {
                            object : InputStream() {
                                override fun read(): Int = throw IOException("read failed")
                            }
                        } else {
                            it.byteInputStream()
                        }
                    },
                )
            assertEquals(4, issues.count { it.kind == ManifestV2ProviderIssueKind.InvalidName })
            assertEquals(2, issues.count { it.kind == ManifestV2ProviderIssueKind.Unavailable })
            assertEquals(listOf("ok"), target.list()?.toList())
            assertEquals("ok", File(target, "ok").readText())
        }

    @Test
    fun bothDurabilityModesRejectSizeDriftAndAcceptUnknownOrEmptyFiles() =
        runTest {
            for (durable in listOf(false, true)) {
                val folder = staging.newFolder()
                val file = File(folder, "payload")
                for (wrongSize in listOf(0L, 2L, 4L)) {
                    val failure =
                        runCatching {
                            copyProviderFile(file, wrongSize, durable = durable) { "abc".byteInputStream() }
                        }
                    assertTrue(failure.exceptionOrNull() is IllegalStateException)
                    assertFalse(file.exists())
                }
                copyProviderFile(file, durable = durable) { "abc".byteInputStream() }
                assertEquals("abc", file.readText())
                val empty = File(folder, "empty")
                copyProviderFile(empty, 0L, durable = durable) { "".byteInputStream() }
                assertTrue(empty.isFile && empty.length() == 0L)
            }
        }

    @Test
    fun temporaryFolderStillRejectsIncompleteChildren() =
        runTest {
            val target = staging.newFolder()
            val issues =
                stageProviderTree(
                    "root",
                    target,
                    durable = false,
                    children = { _, _ -> listOf(child("short", "short").copy(size = 9), child("ok", "ok")) },
                    openFile = { id -> id.byteInputStream() },
                )
            assertEquals(listOf(ManifestV2ProviderIssue(listOf("short"), ManifestV2ProviderIssueKind.Unavailable)), issues)
            assertEquals(listOf("ok"), target.list()?.toList())
        }

    @Test
    fun cancellationPropagatesWithoutApprovingPartialTransfer() =
        runTest {
            val target = staging.newFolder()
            val result =
                runCatching {
                    stageProviderTree(
                        "root",
                        target,
                        children = { _, _ -> listOf(child("partial", "partial")) },
                        openFile = { throw CancellationException("stop") },
                    )
                }
            assertTrue(result.exceptionOrNull() is CancellationException)
            assertFalse(File(target, "partial").exists())
        }

    @Test
    fun enumerationStopsAtManifestLimitsBeforeCopyingExcessiveContent() =
        runTest {
            val wide =
                runCatching {
                    stageProviderTree(
                        "root",
                        staging.newFolder(),
                        children = { _, limit ->
                            assertEquals(10_000, limit)
                            List(limit) { child(it.toString(), it.toString()) }
                        },
                        openFile = { throw AssertionError("oversized listing must not be copied") },
                    )
                }
            assertTrue(wide.exceptionOrNull() is IllegalArgumentException)
            var queries = 0
            val deep =
                runCatching {
                    stageProviderTree(
                        "root",
                        staging.newFolder(),
                        children = { _, _ ->
                            queries += 1
                            listOf(child(queries.toString(), "d", true))
                        },
                        openFile = { throw AssertionError("only directories") },
                    )
                }
            assertTrue(deep.exceptionOrNull() is IllegalArgumentException)
            assertEquals(65, queries)
        }

    private fun child(
        id: String,
        name: String,
        directory: Boolean = false,
    ) = ProviderDocument(id, name, directory, null)
}

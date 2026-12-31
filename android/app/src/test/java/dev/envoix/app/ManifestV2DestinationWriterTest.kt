package dev.envoix.app

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ManifestV2DestinationWriterTest {
    @Test
    fun onePlanReservesExistingAndGeneratedNamesAcrossMixedRoots() {
        val plan = ManifestV2DestinationNames(listOf("report.TXT", "report (2).txt"), listOf("Report (1).txt"))
        assertEquals("report (3).txt", plan.allocate("report.txt", true))
        assertEquals("Report.Txt (1)", plan.allocate("Report.Txt", false))
        assertEquals("report (3) (1).txt", plan.allocate("report (3).txt", true))
        assertEquals("report (4).txt", plan.allocate("report.txt", true))
        assertEquals("é", plan.allocate("e\u0301", false))
        assertEquals("É (1)", plan.allocate("É", false))
    }

    @Test
    fun longNamesStayValidWhenEveryRootHasTheSameRequestedName() {
        val name = "🌲".repeat(62) + "森.txt"
        assertEquals(MANIFEST_V2_COMPONENT_BYTES, name.toByteArray().size)
        val plan = ManifestV2DestinationNames(emptyList(), listOf(name))
        val batch = List(1_024) { plan.allocate(name, true) }
        assertEquals(batch.size, batch.toSet().size)
        for ((index, candidate) in batch.withIndex()) {
            assertEquals(candidate, providerComponent(candidate))
            assertTrue(candidate.endsWith(" (${index + 1}).txt"))
            assertTrue('\uFFFD' !in candidate)
        }
        val longExtension = "f." + "x".repeat(253)
        val allocated = manifestV2KeepBothName(longExtension, 100, true)
        assertEquals(MANIFEST_V2_COMPONENT_BYTES, allocated.toByteArray().size)
        assertTrue(allocated.endsWith(" (100)"))
    }

    @Test
    fun batchesRejectEmptyAndUnsafeRootComponents() {
        val plan = ManifestV2DestinationNames(emptyList(), emptyList())
        for (name in listOf("", "..", "a/b", "a\\b", "a\nb", "a".repeat(256))) {
            assertTrue(runCatching { plan.allocate(name, true) }.isFailure)
        }
    }

    @Test
    fun keepBothPreservesFileExtension() {
        assertEquals("report (1).txt", manifestV2KeepBothName("report.txt", 1, true))
        assertEquals(".gitignore (1)", manifestV2KeepBothName(".gitignore", 1, true))
    }

    @Test
    fun keepBothTreatsDotsInDirectoryNamesAsOrdinaryCharacters() {
        assertEquals("Folder.v1 (1)", manifestV2KeepBothName("Folder.v1", 1, false))
    }
}

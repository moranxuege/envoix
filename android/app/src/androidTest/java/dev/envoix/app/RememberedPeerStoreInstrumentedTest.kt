package dev.envoix.app

import android.content.Context
import androidx.test.core.app.ApplicationProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import dev.envoix.app.ffi.FfiApplicationErrorCode
import dev.envoix.app.ffi.FfiApplicationException
import dev.envoix.app.ffi.FfiApplicationVaultException
import dev.envoix.app.ffi.deriveRememberedPresenceTag
import dev.envoix.app.ffi.releaseProtectedRememberedCredential
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.security.KeyStore
import java.util.UUID

@RunWith(AndroidJUnit4::class)
class RememberedPeerStoreInstrumentedTest {
    private val context = ApplicationProvider.getApplicationContext<Context>()

    @Test
    fun sessionOwnsTheProcessHandleAndKeepsTheProtectedRecord() {
        val environment = TestEnvironment(context)
        val store = environment.open()
        try {
            val peer = store.prepare("phone", "broker", "relay")
            val id = peer.relationshipId
            val initial = opaqueCredential(0x33)
            assertTrue(store.create(peer, initial, 0))
            val loaded = checkNotNull(store.load(id))
            assertThrows(IllegalStateException::class.java) { store.registerSessionCredential(loaded) }
            assertTrue(store.acquireSession(id))
            val first = store.registerSessionCredential(loaded)
            assertEquals(first, store.registerSessionCredential(loaded))
            assertFalse(store.acquireSession(id))
            val tag = deriveRememberedPresenceTag(first, 0uL)
            store.releaseSession(id)
            assertFalse(releaseProtectedRememberedCredential(first))
            assertArrayEquals(initial, store.load(id)?.opaqueCredential)

            assertTrue(store.acquireSession(id))
            val next = store.registerSessionCredential(checkNotNull(store.load(id)))
            assertNotEquals(first, next)
            assertEquals(tag, deriveRememberedPresenceTag(next, 0uL))
            store.close()
            assertFalse(releaseProtectedRememberedCredential(next))
        } finally {
            store.close()
            environment.cleanup()
        }
    }

    @Test
    fun engineOwnsRoundTripRotationRestartAndRevocation() {
        val environment = TestEnvironment(context)
        var store = environment.open()
        val first = store.prepare("first", "broker", "relay")
        val second = store.prepare("second", "broker", "relay")
        val initialCredential = opaqueCredential(0x21)
        val rotatedCredential = opaqueCredential(0x42)
        try {
            assertTrue(store.create(first, initialCredential, 0))
            val firstFile = environment.credentialFiles().single()
            val firstEnvelope = firstFile.readBytes()

            assertTrue(store.create(second, initialCredential, 0))
            val secondFile = environment.credentialFiles().single { it != firstFile }
            assertNotEquals(
                firstEnvelope.copyOfRange(1, 13).toList(),
                secondFile.readBytes().copyOfRange(1, 13).toList(),
            )

            store.close()
            store = environment.open()
            assertArrayEquals(
                initialCredential,
                store.load(first.relationshipId)?.opaqueCredential,
            )

            assertTrue(store.rotate(first.relationshipId, rotatedCredential, 1))
            val rotated = requireNotNull(store.load(first.relationshipId))
            assertArrayEquals(rotatedCredential, rotated.opaqueCredential)
            assertEquals(0L, rotated.summary.previousGeneration)
            assertNotEquals(
                firstEnvelope.copyOfRange(1, 13).toList(),
                firstFile.readBytes().copyOfRange(1, 13).toList(),
            )

            store.delete(first.relationshipId)
            assertNull(store.load(first.relationshipId))
            assertFalse(firstFile.exists())
            assertTrue(secondFile.exists())
        } finally {
            store.close()
            environment.cleanup()
        }
    }

    @Test
    fun authenticatedGenerationAdvancesOnceAndPreviousRetryIsIdempotent() {
        val environment = TestEnvironment(context)
        val store = environment.open()
        val pending = store.prepare("control", "broker", "relay")
        try {
            assertTrue(store.create(pending, opaqueCredential(0x11), 7))
            assertTrue(
                store.advanceAfterPeerAuthentication(
                    pending.relationshipId,
                    opaqueCredential(0x22),
                    7,
                ),
            )
            val advanced = requireNotNull(store.load(pending.relationshipId))
            assertEquals(8L, advanced.summary.generation)
            assertEquals(7L, advanced.summary.previousGeneration)

            assertTrue(
                store.advanceAfterPeerAuthentication(
                    pending.relationshipId,
                    opaqueCredential(0x33),
                    7,
                ),
            )
            assertEquals(
                8L,
                requireNotNull(store.load(pending.relationshipId)).summary.generation,
            )
            assertFalse(
                store.advanceAfterPeerAuthentication(
                    pending.relationshipId,
                    opaqueCredential(0x44),
                    6,
                ),
            )
            assertFalse(
                store.advanceAfterPeerAuthentication(
                    pending.relationshipId,
                    opaqueCredential(0x55),
                    Long.MAX_VALUE,
                ),
            )
        } finally {
            store.close()
            environment.cleanup()
        }
    }

    @Test
    fun modifiedCiphertextFailsClosedUntilExplicitDelete() {
        val environment = TestEnvironment(context)
        val store = environment.open()
        val pending = store.prepare("corrupt", "broker", "relay")
        try {
            assertTrue(store.create(pending, opaqueCredential(0x31), 0))
            val file = environment.credentialFiles().single()
            val envelope = file.readBytes()
            envelope[envelope.lastIndex] = (envelope.last().toInt() xor 1).toByte()
            file.writeBytes(envelope)

            assertApplicationError(FfiApplicationErrorCode.VAULT_CORRUPT) {
                store.load(pending.relationshipId)
            }
            assertTrue(store.peers().any { it.relationshipId == pending.relationshipId })
            assertTrue(file.exists())
            store.delete(pending.relationshipId)
            assertFalse(store.peers().any { it.relationshipId == pending.relationshipId })
            assertFalse(file.exists())
        } finally {
            store.close()
            environment.cleanup()
        }
    }

    @Test
    fun missingCiphertextIsTypedUntilExplicitDelete() {
        val environment = TestEnvironment(context)
        val store = environment.open()
        val pending = store.prepare("missing", "broker", "relay")
        try {
            assertTrue(store.create(pending, opaqueCredential(0x51), 0))
            assertTrue(environment.credentialFiles().single().delete())

            assertApplicationError(FfiApplicationErrorCode.VAULT_CORRUPT) {
                store.load(pending.relationshipId)
            }
            assertTrue(store.peers().any { it.relationshipId == pending.relationshipId })
            store.delete(pending.relationshipId)
            assertFalse(store.peers().any { it.relationshipId == pending.relationshipId })
        } finally {
            store.close()
            environment.cleanup()
        }
    }

    @Test
    fun persistentEngineRejectsSecondOwnerAndLegacyStateWithoutMutation() {
        val owned = TestEnvironment(context)
        try {
            owned.open().use { owner ->
                assertApplicationError(FfiApplicationErrorCode.STATE_ALREADY_OWNED) {
                    owned.open().close()
                }
                assertTrue(owner.peers().isEmpty())
            }
            owned.open().use { reopened ->
                assertTrue(reopened.peers().isEmpty())
            }
        } finally {
            owned.cleanup()
        }

        val legacy = TestEnvironment(context)
        val legacyFile = File(legacy.stateDirectory.apply { mkdirs() }, "engine-state-v1.json")
        val bytes = "legacy bytes are not decoded".toByteArray()
        legacyFile.writeBytes(bytes)
        try {
            assertApplicationError(FfiApplicationErrorCode.UNSUPPORTED_PERSISTENT_STATE) {
                legacy.open()
            }
            assertArrayEquals(bytes, legacyFile.readBytes())
        } finally {
            legacy.cleanup()
        }
    }

    @Test
    fun retryingOwnerWaitsForTheStoreAndPreservesItsExistingPairing() {
        val environment = TestEnvironment(context)
        try {
            val retrying = environment.retryingOwner()
            val relationship =
                environment.open().use { first ->
                    val pending = first.prepare("Existing peer", "udp://broker.example:8555", "")
                    assertTrue(first.create(pending, opaqueCredential(7), 4))
                    assertApplicationError(FfiApplicationErrorCode.STATE_ALREADY_OWNED) { retrying.peers() }
                    pending.relationshipId
                }
            retrying.use {
                assertEquals(relationship, it.peers().single().relationshipId)
                assertEquals(4L, it.peers().single().generation)
                assertApplicationError(FfiApplicationErrorCode.STATE_ALREADY_OWNED) { environment.open().close() }
            }
            assertThrows(IllegalStateException::class.java) { retrying.peers() }
            environment.open().use { assertEquals(relationship, it.peers().single().relationshipId) }
        } finally {
            environment.cleanup()
        }
    }

    @Test
    fun closingAnUnavailableOwnerDoesNotOpenOrReplaceLegacyData() {
        val environment = TestEnvironment(context)
        try {
            val root = environment.stateDirectory.apply { mkdirs() }
            val legacy = root.resolve("engine-state-v1.json")
            legacy.writeText("legacy marker")
            environment.retryingOwner().close()
            environment.retryingOwner().use { store ->
                repeat(2) {
                    assertApplicationError(FfiApplicationErrorCode.UNSUPPORTED_PERSISTENT_STATE) { store.peers() }
                }
            }
            assertEquals("legacy marker", legacy.readText())
            assertFalse(root.resolve("engine-state-v2.json").exists())
        } finally {
            environment.cleanup()
        }
    }

    @Test
    fun vaultRejectsUnsafeReferencesAndOversizedValuesBeforeCryptography() {
        val environment = TestEnvironment(context)
        val vault = AndroidApplicationVault(environment.vaultDirectory, environment.keyAlias)
        try {
            assertThrows(FfiApplicationVaultException.InvalidRequest::class.java) {
                vault.contains("../credential")
            }
            assertThrows(FfiApplicationVaultException.InvalidRequest::class.java) {
                vault.store("credential", ByteArray(64 * 1024 + 1))
            }
            environment.vaultDirectory.mkdirs()
            File(environment.vaultDirectory, "credential.bin").writeBytes(ByteArray(64 * 1024 + 30))
            assertThrows(FfiApplicationVaultException.CorruptData::class.java) {
                vault.load("credential")
            }
        } finally {
            environment.cleanup()
        }
    }

    private fun assertApplicationError(
        code: FfiApplicationErrorCode,
        operation: () -> Unit,
    ) {
        val error = assertThrows(FfiApplicationException.Failed::class.java) { operation() }
        assertEquals(code, error.code)
    }

    private fun opaqueCredential(seed: Int): ByteArray =
        byteArrayOf(
            'E'.code.toByte(),
            'N'.code.toByte(),
            'V'.code.toByte(),
            'R'.code.toByte(),
            1,
        ) +
            ByteArray(32) { (seed + it).toByte() }
}

private class TestEnvironment(
    context: Context,
) {
    private val root =
        File(context.noBackupFilesDir, "relationship-engine-tests/${UUID.randomUUID()}")
    val stateDirectory = File(root, "state")
    val vaultDirectory = File(root, "vault")
    val keyAlias = "dev.envoix.application-vault.test.${UUID.randomUUID()}"

    fun open(): RememberedPeerStore = RememberedPeerStore.openForTesting(stateDirectory, vaultDirectory, keyAlias)

    fun retryingOwner(): RememberedPeerStore =
        RememberedPeerStore.persistentOwner(stateDirectory, AndroidApplicationVault(vaultDirectory, keyAlias))

    fun credentialFiles(): List<File> = vaultDirectory.listFiles()?.filter { it.isFile && it.extension == "bin" }.orEmpty()

    fun cleanup() {
        val keyStore = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        if (keyStore.containsAlias(keyAlias)) keyStore.deleteEntry(keyAlias)
        root.deleteRecursively()
    }
}

package dev.envoix.app

import android.net.Uri
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.google.zxing.common.BitMatrix
import com.google.zxing.qrcode.decoder.Decoder
import dev.envoix.app.ffi.FfiApplicationEngine
import dev.envoix.app.ffi.FfiApplicationErrorCode
import dev.envoix.app.ffi.FfiApplicationEvent
import dev.envoix.app.ffi.FfiApplicationEventEnvelope
import dev.envoix.app.ffi.FfiApplicationException
import dev.envoix.app.ffi.FfiApplyOutcome
import dev.envoix.app.ffi.envoixApplicationBindingInfo
import dev.envoix.app.ffi.envoixCoreInfo
import dev.envoix.app.ui.BrowserSharePhase
import dev.envoix.app.ui.BrowserShareSession
import dev.envoix.app.ui.QR_QUIET_ZONE_MODULES
import dev.envoix.app.ui.TransferDraftPreparationState
import dev.envoix.app.ui.TransferSourcePreparationCoordinator
import dev.envoix.app.ui.TransferSourcePreparationMessages
import dev.envoix.app.ui.encodeQrMatrix
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.net.Socket
import java.nio.file.Files
import java.util.zip.ZipFile

@RunWith(AndroidJUnit4::class)
class TypedApplicationBindingInstrumentedTest {
    @Test
    fun browserShareServesOnlyWhileTheSheetOwnsTheSelection() =
        runBlocking {
            val root = Files.createTempDirectory("envoix-browser-share").toFile()
            val draft = TransferDraftPreparationState(temporaryCache = root)
            val temporaryRoot = checkNotNull(draft.temporaryRoot)
            val store = temporaryRoot.resolve("jobs").path
            val session = BrowserShareSession(draft, this)
            try {
                assertTrue("foreground_web_share_v1" in envoixCoreInfo().capabilities)
                val file = File(root, "note.txt").apply { writeText("browser fixture") }
                val gateway = ManifestV2JobGateway.shared
                val job = gateway.create(store, "never")
                val context = InstrumentationRegistry.getInstrumentation().targetContext
                val source = ManifestV2Source(Uri.fromFile(file), false, file.name, file.length())
                val truncated = source.copy(expectedSize = file.length() + 1)
                val failed =
                    runCatching { ManifestV2SourceStager.stage(context, job.jobId, truncated, temporaryRoot) }
                assertTrue(failed.exceptionOrNull() is IllegalStateException)
                assertTrue(ManifestV2SourceStager.stagingRoot(context, job.jobId, temporaryRoot).list().isNullOrEmpty())

                val staged = ManifestV2SourceStager.stage(context, job.jobId, source, temporaryRoot)
                val snapshot =
                    gateway.addStagedProviderRoot(
                        store,
                        job.jobId,
                        ManifestV2SourceStager.stagedProviderRoot(source, staged),
                    )
                draft.jobStoreDirectory.value = store
                draft.preparedJobId.value = job.jobId
                draft.summary.value = snapshot
                assertFalse(session.ready)
                draft.preparedSources += ManifestV2SourceStager.preparedSource(source, staged.root, snapshot.selections.single())
                assertTrue(session.ready)

                // Add two full picker batches and a tail to an existing selection.
                val extra = List(65) { index -> File(root, "资料 $index.txt").apply { writeText("payload-$index") } }
                val files = listOf(file) + extra
                val uris = files.map { Uri.fromFile(it) }
                withTimeout(15_000) {
                    TransferSourcePreparationCoordinator(context, this).intents.addSources(
                        draft,
                        uris,
                        false,
                        "never",
                        TransferSourcePreparationMessages("prepare", "remove", "changed", "authorize"),
                    )
                }
                assertTrue(draft.error.value, draft.error.value == null)
                val updated = checkNotNull(draft.summary.value)
                assertEquals(files.size, updated.inventory.fileCount)
                assertEquals(uris, draft.preparedSources.map { it.source.uri })
                assertEquals(files.map { it.name }, draft.preparedSources.map { it.source.displayName })
                assertTrue(session.ready)
                val local = "127.0.0.1"
                session.start(local)
                session.stop()
                assertTrue(session.ready)
                session.start(local)
                withTimeout(5_000) {
                    while (session.phase == BrowserSharePhase.Starting) delay(20)
                }
                assertEquals(BrowserSharePhase.Serving, session.phase)
                assertFalse(draft.acceptsPreparationChanges())
                val link = checkNotNull(session.link)
                val matrix = encodeQrMatrix(link)
                val modules = BitMatrix(matrix.width - 2 * QR_QUIET_ZONE_MODULES)
                for (y in 0 until modules.height) {
                    for (x in 0 until modules.width) {
                        if (matrix[x + QR_QUIET_ZONE_MODULES, y + QR_QUIET_ZONE_MODULES]) modules.set(x, y)
                    }
                }
                assertTrue(Decoder().decode(modules).text == link)
                val uri = Uri.parse(link)
                verifyBrowserArchive(uri, files, File(root, "download.zip"))
                files.forEachIndexed { id, expected ->
                    val response =
                        Socket(local, uri.port).use { socket ->
                            socket.soTimeout = 5_000
                            val request = "GET ${uri.path}/d/$id HTTP/1.1\r\nHost: ${uri.authority}\r\nConnection: close\r\n\r\n"
                            socket.getOutputStream().write(request.toByteArray())
                            socket.getInputStream().bufferedReader().readText()
                        }
                    assertTrue(response.startsWith("HTTP/1.1 200 "))
                    assertEquals(expected.readText(), response.substringAfter("\r\n\r\n"))
                }
                session.stop()
                withTimeout(3_000) {
                    while (runCatching { Socket(local, uri.port).close() }.isSuccess) delay(20)
                }
                assertTrue(session.ready)
                assertTrue(session.link == null)
                assertFalse(draft.transferOwnership())
                assertTrue(draft.discard())
                withTimeout(3_000) {
                    while (temporaryRoot.exists()) delay(20)
                }
                assertEquals("browser fixture", file.readText())
            } finally {
                session.stop()
                root.deleteRecursively()
            }
        }

    private fun verifyBrowserArchive(
        uri: Uri,
        files: List<File>,
        destination: File,
    ) {
        // Use connection-close framing for this tiny binary fixture. The
        // Android ZIP reader independently checks the server's directory.
        Socket(uri.host, uri.port).use { socket ->
            socket.soTimeout = 5_000
            val request = "GET ${uri.path}/all.zip HTTP/1.0\r\nHost: ${uri.authority}\r\n\r\n"
            socket.getOutputStream().write(request.toByteArray())
            val bytes = socket.getInputStream().readBytes()
            val header = bytes.toString(Charsets.ISO_8859_1).substringBefore("\r\n\r\n")
            assertTrue(header.startsWith("HTTP/1.0 200 "))
            assertTrue(header.contains("content-type: application/zip"))
            destination.writeBytes(bytes.copyOfRange(header.length + "\r\n\r\n".length, bytes.size))
        }
        ZipFile(destination).use { zip ->
            assertEquals(files.size, zip.size())
            files.forEach { file ->
                val entry = checkNotNull(zip.getEntry(file.name))
                val content = zip.getInputStream(entry).bufferedReader().use { it.readText() }
                assertEquals(file.readText(), content)
            }
        }
    }

    @Test
    fun typedEventsRebuildSnapshotAndReportGaps() {
        validateApplicationBinding(envoixCoreInfo(), envoixApplicationBindingInfo())
        FfiApplicationEngine().use { engine ->
            val observed =
                FfiApplicationEventEnvelope(
                    contractVersion = EXPECTED_APPLICATION_CONTRACT_VERSION,
                    sequence = 1uL,
                    event =
                        FfiApplicationEvent.DeviceObserved(
                            deviceId = "device_binding_fixture",
                            displayName = "Binding Fixture",
                        ),
                )
            assertEquals(FfiApplyOutcome.APPLIED, engine.apply(observed))
            assertEquals(FfiApplyOutcome.IGNORED_DUPLICATE, engine.apply(observed))

            val snapshot = engine.snapshot()
            assertEquals(1uL, snapshot.lastSequence)
            assertEquals(listOf("device_binding_fixture"), snapshot.devices.map { it.id })

            val gap =
                FfiApplicationEventEnvelope(
                    contractVersion = EXPECTED_APPLICATION_CONTRACT_VERSION,
                    sequence = 3uL,
                    event =
                        FfiApplicationEvent.DeviceObserved(
                            deviceId = "device_gap_fixture",
                            displayName = "Gap Fixture",
                        ),
                )
            val failure = runCatching { engine.apply(gap) }.exceptionOrNull()
            assertTrue(failure is FfiApplicationException.Failed)
            assertEquals(
                FfiApplicationErrorCode.EVENT_GAP,
                (failure as FfiApplicationException.Failed).code,
            )
        }
    }
}

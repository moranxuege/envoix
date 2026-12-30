package dev.envoix.app.ui

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import dev.envoix.app.EXPECTED_FFI_API_VERSION
import dev.envoix.app.ManifestV2JobState
import dev.envoix.app.ffi.FfiWebShareV2
import dev.envoix.app.ffi.envoixCoreInfo
import dev.envoix.app.ffi.restoreTransferJobV2
import dev.envoix.app.ffi.startWebShareV2
import dev.envoix.app.ffi.webShareAddresses
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.withLock

private const val SHARE_STATUS_INTERVAL_MS = 1_000L

internal enum class BrowserSharePhase { Selecting, Starting, Serving, Draining, Ended, Failed }

/** Owned by one foreground sheet. No Room, TransferService or saved link. */
internal class BrowserShareSession(
    private val draft: TransferDraftPreparationState,
    private val scope: CoroutineScope,
) {
    var phase by mutableStateOf(BrowserSharePhase.Selecting)
        private set
    private var serving: Job? = null
    private var handle: FfiWebShareV2? = null

    val link: String? get() = handle?.url()
    val expiresUnixMs: Long get() = handle?.expiresUnixMs()?.toLong() ?: 0L
    val active: Boolean get() = draft.startSubmitted.value

    val ready: Boolean
        get() {
            val summary = draft.summary.value ?: return false
            return draft.temporaryRoot != null &&
                draft.acceptsPreparationChanges() &&
                draft.preparingCount.value == 0 &&
                summary.state == ManifestV2JobState.ReadyToSend &&
                summary.jobId == draft.preparedJobId.value &&
                summary.inventory.fileCount > 0 &&
                summary.selections.map { it.rootItemId } == draft.preparedSources.map { it.rootItemId }
        }

    fun addresses(): List<String> =
        runCatching {
            val core = envoixCoreInfo()
            check(core.ffiApiVersion == EXPECTED_FFI_API_VERSION && "foreground_web_share_v1" in core.capabilities)
            webShareAddresses()
        }.getOrDefault(emptyList())

    fun start(address: String) {
        if (!ready || address.isBlank()) return
        draft.startSubmitted.value = true
        phase = BrowserSharePhase.Starting
        serving =
            scope.launch {
                try {
                    val opened =
                        draft.mutex.withLock {
                            val store = checkNotNull(draft.jobStoreDirectory.value)
                            val id = checkNotNull(draft.preparedJobId.value)
                            restoreTransferJobV2(store, id).use { job ->
                                ensureActive()
                                startWebShareV2(job, address)
                            }
                        }
                    opened.use { share ->
                        try {
                            ensureActive()
                            handle = share
                            phase = BrowserSharePhase.Serving
                            while (share.isRunning()) {
                                if (System.currentTimeMillis() >= expiresUnixMs) phase = BrowserSharePhase.Draining
                                delay(SHARE_STATUS_INTERVAL_MS)
                            }
                        } finally {
                            share.stop()
                        }
                    }
                    phase = BrowserSharePhase.Ended
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    if (isActive) phase = BrowserSharePhase.Failed
                } finally {
                    if (isActive) release()
                }
            }
    }

    fun stop() {
        if (!active) return
        handle?.stop()
        serving?.cancel()
        release()
        phase = BrowserSharePhase.Ended
    }

    private fun release() {
        handle = null
        serving = null
        draft.startSubmitted.value = false
    }
}

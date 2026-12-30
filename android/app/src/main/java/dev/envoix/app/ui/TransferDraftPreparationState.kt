package dev.envoix.app.ui

import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import dev.envoix.app.CreatedInvite
import dev.envoix.app.LogStore
import dev.envoix.app.ManifestSourceCache
import dev.envoix.app.ManifestV2JobGateway
import dev.envoix.app.ManifestV2JobSnapshot
import dev.envoix.app.PreparedManifestV2Source
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.nio.file.LinkOption
import java.util.UUID
import kotlin.io.path.ExperimentalPathApi
import kotlin.io.path.deleteRecursively

/** Only app-private browser drafts can be abandoned when Android kills
 * the process. A new foreground sheet always has a different root. */
internal object BrowserShareCache {
    private const val PREFIX = "envoix-browser-"

    fun newRoot(cache: File): File = cache.resolve(PREFIX + UUID.randomUUID())

    fun cleanAtLaunch(cache: File): Job? {
        // Capture names before any Activity starts. Never rescan on the
        // worker, which could then see a newly opened sheet.
        val abandoned = cache.listFiles { _, name -> name.startsWith(PREFIX) }
        if (abandoned.isNullOrEmpty()) return null
        return CoroutineScope(Dispatchers.IO).launch { abandoned.forEach(::discard) }
    }

    @OptIn(ExperimentalPathApi::class)
    fun discard(root: File) {
        val name = root.name
        if (!name.startsWith(PREFIX)) return
        val id = runCatching { UUID.fromString(name.removePrefix(PREFIX)) }.getOrNull() ?: return
        if (name != PREFIX + id) return
        val path = root.toPath()
        if (!Files.isDirectory(path, LinkOption.NOFOLLOW_LINKS)) return
        try {
            path.deleteRecursively()
        } catch (error: IOException) {
            LogStore.append("browser_share cleanup_deferred kind=${error.javaClass.simpleName}")
        }
    }
}

/**
 * Scoped ownership for an unstarted Manifest v2 job.
 * It is deliberately memory-only and never searches the global job store.
 */
internal class TransferDraftPreparationState(
    initialRole: String = "send",
    showQrInitially: Boolean = false,
    private val jobGateway: ManifestV2JobGateway = ManifestV2JobGateway.shared,
    temporaryCache: File? = null,
    private val onDiscard: (TransferDraftPreparationState) -> Unit = { it.launchCleanup() },
) {
    val temporaryRoot = temporaryCache?.let(BrowserShareCache::newRoot)
    val preparedSources = mutableStateListOf<PreparedManifestV2Source>()
    val preparedJobId = mutableStateOf<String?>(null)
    val jobStoreDirectory = mutableStateOf<String?>(null)
    val stagingRootDirectory = mutableStateOf<String?>(null)
    val summary = mutableStateOf<ManifestV2JobSnapshot?>(null)
    val preparingCount = mutableStateOf(0)
    val error = mutableStateOf<String?>(null)
    val sourceAwaitingReauthorization = mutableStateOf<PreparedManifestV2Source?>(null)
    val startSubmitted = mutableStateOf(false)
    val role = mutableStateOf(initialRole)
    val typedCode = mutableStateOf("")
    val invitationInput = mutableStateOf<String?>(null)
    val generatedInvite = mutableStateOf<CreatedInvite?>(null)
    val generatedInviteRole = mutableStateOf<String?>(null)
    val scannedBroker = mutableStateOf<String?>(null)
    val scannedRelay = mutableStateOf<String?>(null)
    val roleChangeNotice = mutableStateOf<String?>(null)
    val topMode = mutableStateOf(if (showQrInitially) "show" else "closed")
    val rendezvousBusy = mutableStateOf(false)
    val rendezvousError = mutableStateOf<String?>(null)
    val initialPairingInputApplied = mutableStateOf(false)
    val mutex = Mutex()

    private val cleanupScope = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private var disposition = DraftDisposition.Active

    /**
     * Atomically moves staged data to TransferService ownership exactly once.
     * A duplicate delivery completion or a discarded draft cannot start again.
     */
    @Synchronized
    fun transferOwnership(): Boolean =
        when (disposition) {
            DraftDisposition.Active ->
                if (temporaryRoot != null) {
                    false
                } else {
                    disposition = DraftDisposition.Transferred
                    true
                }
            DraftDisposition.Transferred -> false
            DraftDisposition.Discarded -> false
        }

    @Synchronized
    fun ownershipWasTransferred(): Boolean = disposition == DraftDisposition.Transferred

    /**
     * Returns a claimed receive draft to editable state after the exact
     * receiver attempt has been canceled because its room Accept failed.
     */
    @Synchronized
    fun rollbackTransferredOwnership(): Boolean =
        if (disposition == DraftDisposition.Transferred) {
            disposition = DraftDisposition.Active
            true
        } else {
            false
        }

    /** Prevents queued picker work from recreating staging after disposition. */
    @Synchronized
    fun acceptsPreparationChanges(): Boolean = disposition == DraftDisposition.Active && !startSubmitted.value

    /** Schedules exact, serialized cleanup once. Started drafts are retained. */
    fun discard(): Boolean {
        val accepted =
            synchronized(this) {
                if (disposition != DraftDisposition.Active) {
                    false
                } else {
                    disposition = DraftDisposition.Discarded
                    true
                }
            }
        if (accepted) onDiscard(this)
        return accepted
    }

    private fun launchCleanup() {
        cleanupScope.launch {
            mutex.withLock {
                if (temporaryRoot != null) {
                    // A temporary share owns this entire generated subtree.
                    BrowserShareCache.discard(temporaryRoot)
                    return@withLock
                }
                val jobId = preparedJobId.value ?: return@withLock
                val store = jobStoreDirectory.value ?: return@withLock
                val files = File(store).parentFile?.parentFile ?: return@withLock
                if (files.resolve("manifest-v2/jobs").absolutePath != store ||
                    files.resolve("manifest-v2/source-staging/$jobId").absolutePath != stagingRootDirectory.value
                ) {
                    return@withLock
                }
                try {
                    jobGateway.cancel(store, jobId)
                    ManifestSourceCache.discard(files, jobId)
                } catch (error: Exception) {
                    LogStore.append("manifest_sources cancellation_deferred kind=${error.javaClass.simpleName}")
                }
            }
        }
    }

    private enum class DraftDisposition {
        Active,
        Transferred,
        Discarded,
    }
}

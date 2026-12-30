package dev.envoix.app.ui

import android.content.Context
import android.net.Uri
import dev.envoix.app.ManifestV2JobGateway
import dev.envoix.app.ManifestV2Source
import dev.envoix.app.ManifestV2SourceDecision
import dev.envoix.app.ManifestV2SourceStager
import dev.envoix.app.ManifestV2StageResult
import dev.envoix.app.PreparedManifestV2Source
import dev.envoix.app.TransferService
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext

// Bound unpublished staging and let the UI show progress between picker batches.
private const val PROVIDER_ROOTS_PER_BATCH = 32

internal data class TransferSourcePreparationMessages(
    val prepareFailed: String,
    val removeFailed: String,
    val selectionChanged: String,
    val authorizationFailed: String,
)

internal data class TransferSourcePreparationIntents(
    val addSources: (
        TransferDraftPreparationState,
        List<Uri>,
        Boolean,
        String,
        TransferSourcePreparationMessages,
    ) -> Unit,
    val removeSource: (
        TransferDraftPreparationState,
        PreparedManifestV2Source,
        TransferSourcePreparationMessages,
    ) -> Unit,
    val approvePartial: (TransferDraftPreparationState, PreparedManifestV2Source) -> Unit,
    val reauthorizeSource: (
        TransferDraftPreparationState,
        PreparedManifestV2Source,
        Uri,
        TransferSourcePreparationMessages,
    ) -> Unit,
)

/** Executes Android provider and native-job effects outside the Composable. */
internal class TransferSourcePreparationCoordinator(
    context: Context,
    private val scope: CoroutineScope,
    private val jobGateway: ManifestV2JobGateway = ManifestV2JobGateway.shared,
) {
    private val appContext = context.applicationContext

    val intents =
        TransferSourcePreparationIntents(
            addSources = ::addSources,
            removeSource = ::removeSource,
            approvePartial = ::approvePartial,
            reauthorizeSource = ::reauthorizeSource,
        )

    private fun addSources(
        preparation: TransferDraftPreparationState,
        uris: List<Uri>,
        directory: Boolean,
        compressionPolicy: String,
        messages: TransferSourcePreparationMessages,
    ) {
        if (uris.isEmpty()) return
        scope.launch {
            preparation.mutex.withLock {
                if (!preparation.acceptsPreparationChanges()) return@withLock
                val known = preparation.preparedSources.mapTo(mutableSetOf()) { it.source.uri }
                val fresh = uris.filter { known.add(it) }
                if (fresh.isEmpty()) return@withLock
                var pending = fresh.size
                preparation.preparingCount.value += pending
                preparation.error.value = null
                try {
                    val store = jobStoreDirectory(preparation)
                    preparation.jobStoreDirectory.value = store
                    val jobId =
                        preparation.preparedJobId.value
                            ?: jobGateway.create(store, compressionPolicy).jobId.also {
                                preparation.preparedJobId.value = it
                                preparation.stagingRootDirectory.value =
                                    ManifestV2SourceStager.stagingRoot(appContext, it, preparation.temporaryRoot).absolutePath
                            }
                    val batchSize = if (directory) 1 else PROVIDER_ROOTS_PER_BATCH
                    for (batch in fresh.chunked(batchSize)) {
                        if (!preparation.acceptsPreparationChanges()) break
                        attachBatch(preparation, store, jobId, batch, directory)
                        pending -= batch.size
                        preparation.preparingCount.value -= batch.size
                    }
                } catch (canceled: CancellationException) {
                    throw canceled
                } catch (error: Throwable) {
                    preparation.error.value = error.message ?: messages.prepareFailed
                } finally {
                    preparation.preparingCount.value -= pending
                }
            }
        }
    }

    private suspend fun attachBatch(
        preparation: TransferDraftPreparationState,
        store: String,
        jobId: String,
        uris: List<Uri>,
        directory: Boolean,
        replacing: PreparedManifestV2Source? = null,
    ) {
        val staged = mutableListOf<Pair<ManifestV2Source, ManifestV2StageResult>>()
        var committed = false
        try {
            withContext(Dispatchers.IO) {
                for (uri in uris) {
                    ensureActive()
                    val source = ManifestV2SourceStager.sourceFromUri(appContext, uri, directory)
                    staged += source to ManifestV2SourceStager.stage(appContext, jobId, source, preparation.temporaryRoot)
                }
            }
            if (!preparation.acceptsPreparationChanges()) return
            // Once Rust can reference these paths, finish the handoff before cancellation
            // can run cleanup. The draft mutex serializes removal and discard.
            withContext(NonCancellable) {
                val roots = staged.map { (source, result) -> ManifestV2SourceStager.stagedProviderRoot(source, result) }
                val snapshot =
                    if (replacing == null) {
                        jobGateway.addStagedProviderRoots(store, jobId, roots)
                    } else {
                        jobGateway.reauthorizeStagedProviderSource(store, jobId, replacing.rootItemId, roots.single())
                    }
                committed = true
                if (replacing == null) {
                    val previous = preparation.preparedSources.map { it.rootItemId }
                    val added = snapshot.appendedSelections(previous, staged.size)
                    val prepared =
                        staged.mapIndexed { index, (source, result) ->
                            ManifestV2SourceStager.preparedSource(source, result.root, added[index])
                        }
                    preparation.preparedSources.addAll(prepared)
                } else {
                    val (source, result) = staged.single()
                    val index = preparation.preparedSources.indexOf(replacing)
                    preparation.preparedSources[index] =
                        ManifestV2SourceStager.parsePreparedSnapshot(source, result.root, snapshot, replacing.rootItemId)
                    withContext(Dispatchers.IO) { replacing.localRoot.parentFile?.deleteRecursively() }
                }
                preparation.summary.value = snapshot
            }
        } finally {
            if (!committed) {
                withContext(NonCancellable + Dispatchers.IO) {
                    staged.forEach { (_, result) -> result.root.parentFile?.deleteRecursively() }
                }
            }
        }
    }

    private fun removeSource(
        preparation: TransferDraftPreparationState,
        source: PreparedManifestV2Source,
        messages: TransferSourcePreparationMessages,
    ) {
        val jobId = preparation.preparedJobId.value ?: return
        scope.launch {
            preparation.mutex.withLock {
                if (!preparation.acceptsPreparationChanges()) return@withLock
                preparation.preparingCount.value += 1
                try {
                    check(source in preparation.preparedSources) { messages.selectionChanged }
                    withContext(NonCancellable) {
                        val snapshot =
                            jobGateway.resolveSourceIssue(
                                jobStoreDirectory(preparation),
                                jobId,
                                source.rootItemId,
                                ManifestV2SourceDecision.RemoveSelection,
                            )
                        preparation.preparedSources.remove(source)
                        withContext(Dispatchers.IO) { source.localRoot.parentFile?.deleteRecursively() }
                        preparation.summary.value = snapshot
                    }
                } catch (canceled: CancellationException) {
                    throw canceled
                } catch (error: Throwable) {
                    preparation.error.value = error.message ?: messages.removeFailed
                } finally {
                    preparation.preparingCount.value -= 1
                }
            }
        }
    }

    private fun approvePartial(
        preparation: TransferDraftPreparationState,
        source: PreparedManifestV2Source,
    ) {
        val jobId = preparation.preparedJobId.value ?: return
        scope.launch {
            preparation.mutex.withLock {
                if (!preparation.acceptsPreparationChanges()) return@withLock
                val snapshot =
                    jobGateway.resolveSourceIssue(
                        jobStoreDirectory(preparation),
                        jobId,
                        source.rootItemId,
                        ManifestV2SourceDecision.ApprovePartial,
                    )
                val index = preparation.preparedSources.indexOf(source)
                if (index >= 0) {
                    preparation.preparedSources[index] = source.copy(partialApproved = true)
                }
                preparation.summary.value = snapshot
                preparation.error.value = null
            }
        }
    }

    private fun reauthorizeSource(
        preparation: TransferDraftPreparationState,
        previous: PreparedManifestV2Source,
        uri: Uri,
        messages: TransferSourcePreparationMessages,
    ) {
        val jobId = preparation.preparedJobId.value ?: return
        scope.launch {
            preparation.mutex.withLock {
                if (!preparation.acceptsPreparationChanges()) return@withLock
                preparation.preparingCount.value += 1
                preparation.error.value = null
                try {
                    check(previous in preparation.preparedSources) { messages.selectionChanged }
                    attachBatch(
                        preparation,
                        jobStoreDirectory(preparation),
                        jobId,
                        listOf(uri),
                        previous.source.directory,
                        previous,
                    )
                } catch (canceled: CancellationException) {
                    throw canceled
                } catch (error: Throwable) {
                    preparation.error.value = error.message ?: messages.authorizationFailed
                } finally {
                    preparation.preparingCount.value -= 1
                }
            }
        }
    }

    private fun jobStoreDirectory(preparation: TransferDraftPreparationState): String =
        (preparation.temporaryRoot?.resolve("jobs") ?: TransferService.jobStoreDirectory(appContext)).absolutePath
}

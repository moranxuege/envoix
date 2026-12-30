package dev.envoix.app

import android.content.Context
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.util.concurrent.ConcurrentHashMap
import kotlin.io.path.ExperimentalPathApi
import kotlin.io.path.deleteRecursively

/** A canceled card can disappear before its native call releases the files. */
internal object ManifestAttempts {
    private data class Attempt(
        val transferId: Long,
        val sendJobId: String?,
    )

    private val running = ConcurrentHashMap<Job, Attempt>()

    fun track(
        attempt: Job,
        transferId: Long,
        sendJobId: String?,
        onLastSend: (String) -> Unit,
    ) {
        running[attempt] = Attempt(transferId, sendJobId)
        attempt.invokeOnCompletion {
            running.remove(attempt)
            if (sendJobId != null && !reading(sendJobId)) onLastSend(sendJobId)
        }
    }

    fun reading(id: String): Boolean = running.values.any { it.sendJobId == id }

    suspend fun awaitRelease(transferId: Long) {
        for ((job, owner) in running) {
            if (owner.transferId == transferId) job.join()
        }
    }
}

/** Provider copies are private to a send job. Receive receipts have independent owners. */
internal object ManifestSourceCache {
    private const val JOB_ID_LENGTH = 32

    fun validJobId(id: String): Boolean = id.length == JOB_ID_LENGTH && id.all { it in '0'..'9' || it in 'a'..'f' }

    fun retainedJobs(
        context: Context,
        excludingEntryId: String? = null,
    ): Set<String> {
        val queued = RoomOutboxStore.get(context).entries().filterNot { it.id == excludingEntryId }
        return retainedJobs(
            queued.map(RoomOutboxEntry::jobId),
            TransferService.restorableJobIds(context),
            TransferRepository.transfers.value,
        )
    }

    fun retainedJobs(
        queued: List<String>,
        sessions: List<String>,
        activities: List<Transfer>,
    ): Set<String> =
        buildSet {
            addAll(queued)
            addAll(sessions)
            for (transfer in activities) {
                if (transfer.direction != Direction.Send) continue
                if (!transfer.status.isTerminal || (transfer.status == Status.Failed && transfer.retryable)) {
                    transfer.jobId?.let(::add)
                }
            }
        }

    fun scheduleRelease(
        context: Context,
        id: String,
    ) {
        // stopSelf can cancel the service scope before the native call returns.
        val app = context.applicationContext
        CoroutineScope(Dispatchers.IO).launch {
            try {
                releaseIfUnused(app, id)
            } catch (error: Exception) {
                LogStore.append("manifest_sources release_deferred kind=${error.javaClass.simpleName}")
            }
        }
    }

    fun releaseIfUnused(
        context: Context,
        id: String,
        excludingEntryId: String? = null,
    ) {
        if (ManifestAttempts.reading(id) || id in retainedJobs(context, excludingEntryId)) return
        check(discard(context.filesDir, id))
    }

    fun cleanAtLaunch(
        files: File,
        retainedJobs: () -> Set<String>,
    ): Job? {
        // Only capture names before the first Activity starts. A later scan on
        // the worker could pick up a new selection while it is being prepared.
        val manifest = files.resolve("manifest-v2")
        if (!manifest.realDirectory()) return null
        val jobs = manifest.resolve("jobs")
        val candidates = mutableSetOf<String>()

        fun capture(directory: File) {
            if (directory.realDirectory()) directory.list().orEmpty().filterTo(candidates, ::validJobId)
        }

        capture(manifest.resolve("source-staging"))
        if (jobs.realDirectory()) {
            capture(jobs.resolve(".envoix-staging"))
            for (name in jobs.list().orEmpty()) {
                val id =
                    when {
                        name.startsWith("job-") && name.endsWith(".json") -> name.removePrefix("job-").removeSuffix(".json")
                        name.startsWith(".job-") && name.endsWith(".tmp") -> name.removePrefix(".job-").removeSuffix(".tmp")
                        else -> continue
                    }
                if (validJobId(id)) candidates.add(id)
            }
        }
        if (candidates.isEmpty()) return null
        return CoroutineScope(Dispatchers.IO).launch {
            val owners =
                try {
                    retainedJobs()
                } catch (error: Exception) {
                    LogStore.append("manifest_sources ownership_unavailable kind=${error.javaClass.simpleName}")
                    return@launch
                }
            for (id in candidates) {
                if (id !in owners) discard(files, id)
            }
        }
    }

    @Synchronized
    fun discard(
        files: File,
        id: String,
    ): Boolean {
        if (!validJobId(id) || ManifestAttempts.reading(id)) return false
        val manifest = files.resolve("manifest-v2")
        val jobs = manifest.resolve("jobs")
        val staging = manifest.resolve("source-staging")
        val imports = jobs.resolve(".envoix-staging")
        val trees = listOf(staging.resolve(id), imports.resolve(id))
        val records = listOf(jobs.resolve("job-$id.json"), jobs.resolve(".job-$id.tmp"))
        // Check every ancestor before looking through it. A link or unknown
        // file type makes ownership of the entire job uncertain.
        for (directory in listOf(manifest, jobs, staging, imports) + trees) {
            if (!directory.missing() && !directory.realDirectory()) return false
        }
        if (records.any { !it.missing() && !Files.isRegularFile(it.toPath(), NOFOLLOW_LINKS) }) return false
        return try {
            trees.forEach { it.removeTree() }
            records.forEach { Files.deleteIfExists(it.toPath()) }
            true
        } catch (error: IOException) {
            LogStore.append("manifest_sources cleanup_deferred kind=${error.javaClass.simpleName}")
            false
        }
    }
}

internal fun deleteManifestDestinationReceipts(
    files: File,
    jobId: String,
) {
    if (!ManifestSourceCache.validJobId(jobId)) return
    val manifest = files.resolve("manifest-v2")
    val receipts = manifest.resolve("destination-save")
    if (!manifest.realDirectory() || !receipts.realDirectory()) return
    val pattern = Regex("$jobId-(0|[1-9][0-9]*)\\.json(?:\\.tmp)?")
    for (file in receipts.listFiles().orEmpty()) {
        val match = pattern.matchEntire(file.name) ?: continue
        if (match.groupValues[1].toLongOrNull() == null) continue
        if (Files.isRegularFile(file.toPath(), NOFOLLOW_LINKS)) file.delete()
    }
}

internal fun deleteManifestWorkspace(
    files: File,
    transferId: Long,
) {
    if (transferId <= 0) return
    val manifest = files.resolve("manifest-v2")
    val workspaces = manifest.resolve("receiver")
    if (!manifest.realDirectory() || !workspaces.realDirectory()) return
    workspaces.resolve(transferId.toString()).removeTree()
}

private fun File.missing(): Boolean = Files.notExists(toPath(), NOFOLLOW_LINKS)

private fun File.realDirectory(): Boolean = Files.isDirectory(toPath(), NOFOLLOW_LINKS)

@OptIn(ExperimentalPathApi::class)
private fun File.removeTree() {
    if (realDirectory()) toPath().deleteRecursively()
}

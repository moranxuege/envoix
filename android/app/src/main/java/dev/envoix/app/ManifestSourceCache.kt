package dev.envoix.app

import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import kotlin.io.path.ExperimentalPathApi
import kotlin.io.path.deleteRecursively

/** Private provider copies have no live picker owner after process death. */
internal object ManifestSourceCache {
    private const val JOB_ID_LENGTH = 32

    fun validJobId(id: String): Boolean = id.length == JOB_ID_LENGTH && id.all { it in '0'..'9' || it in 'a'..'f' }

    fun cleanAtLaunch(
        files: File,
        retainedJobs: () -> Set<String>,
    ): Job? {
        // Only capture names before the first Activity starts. A later scan on
        // the worker could pick up a new selection while it is being prepared.
        val manifest = files.resolve("manifest-v2")
        val staging = manifest.resolve("source-staging")
        if (!manifest.realDirectory() || !staging.realDirectory()) return null
        val candidates = staging.list { _, name -> validJobId(name) }
        if (candidates.isNullOrEmpty()) return null
        return CoroutineScope(Dispatchers.IO).launch {
            val owners =
                try {
                    retainedJobs()
                } catch (error: Exception) {
                    LogStore.append("manifest_sources ownership_unavailable kind=${error.javaClass.simpleName}")
                    return@launch
                }
            for (id in candidates) {
                if (id !in owners && staging.resolve(id).realDirectory()) discard(files, id)
            }
        }
    }

    fun discard(
        files: File,
        id: String,
    ) {
        if (!validJobId(id)) return
        val manifest = files.resolve("manifest-v2")
        if (!manifest.realDirectory()) return
        val staging = manifest.resolve("source-staging")
        val jobs = manifest.resolve("jobs")
        try {
            if (staging.realDirectory()) staging.removeTree(id)
            if (!jobs.realDirectory()) return
            val imports = jobs.resolve(".envoix-staging")
            if (imports.realDirectory()) imports.removeTree(id)
            for (name in listOf("job-$id.json", ".job-$id.tmp")) {
                val record = jobs.resolve(name).toPath()
                if (Files.isRegularFile(record, NOFOLLOW_LINKS)) Files.deleteIfExists(record)
            }
        } catch (error: IOException) {
            LogStore.append("manifest_sources cleanup_deferred kind=${error.javaClass.simpleName}")
        }
    }

    private fun File.realDirectory(): Boolean = Files.isDirectory(toPath(), NOFOLLOW_LINKS)

    @OptIn(ExperimentalPathApi::class)
    private fun File.removeTree(id: String) {
        val job = resolve(id)
        if (job.realDirectory()) job.toPath().deleteRecursively()
    }
}

package dev.envoix.app

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import java.io.File
import java.io.FileOutputStream
import java.io.InputStream
import java.text.Normalizer

// Mirror the Manifest v2 bounds before copying a provider tree into private storage.
private const val MAX_ENTRIES = 10_000
private const val MAX_DEPTH = 64
internal const val MANIFEST_V2_COMPONENT_BYTES = 255
private const val MAX_PATH_BYTES = 4096
private const val COPY_BUFFER_BYTES = 64 * 1024

internal data class ProviderDocument(
    val id: String?,
    val name: String?,
    val directory: Boolean?,
    val size: Long?,
)

internal fun providerComponent(raw: String?): String? {
    if (raw.isNullOrBlank() || raw == "." || raw == "..") return null
    val name = Normalizer.normalize(raw, Normalizer.Form.NFC)
    if (name.any { it.isISOControl() || it == '/' || it == '\\' }) return null
    return name.takeIf { it.toByteArray().size <= MANIFEST_V2_COMPONENT_BYTES }
}

internal suspend fun stageProviderTree(
    rootId: String,
    destination: File,
    durable: Boolean = true,
    children: (String, Int) -> List<ProviderDocument>,
    openFile: (String) -> InputStream?,
): List<ManifestV2ProviderIssue> {
    val issues = mutableListOf<ManifestV2ProviderIssue>()
    val ancestors = mutableSetOf(rootId)
    val buffer = ByteArray(COPY_BUFFER_BYTES)
    var remaining = MAX_ENTRIES - 1 // Include the selected root.

    suspend fun visit(
        parent: String,
        folder: File,
        relative: List<String>,
    ) {
        currentCoroutineContext().ensureActive()
        val rows =
            try {
                // One extra row distinguishes an exact fit from a truncated listing.
                children(parent, remaining + 1)
            } catch (error: Exception) {
                issues += providerFailure(relative, error)
                return
            }
        require(rows.size <= remaining) { "Folder exceeds the Manifest v2 entry limit" }
        require(rows.isEmpty() || relative.size < MAX_DEPTH) { "Folder exceeds the Manifest v2 depth limit" }
        remaining -= rows.size

        // Detect sibling collisions before the first write, including NFC equivalents.
        val names = rows.map { providerComponent(it.name) }
        val counts =
            names
                .filterNotNull()
                .groupingBy { it }
                .eachCount()
                .toMutableMap()
        for ((index, child) in rows.withIndex()) {
            currentCoroutineContext().ensureActive()
            val name = names[index]
            if (name == null) {
                issues += ManifestV2ProviderIssue(relative, ManifestV2ProviderIssueKind.InvalidName)
                continue
            }
            val path = relative + name
            val count = counts.remove(name) ?: continue
            if (count > 1) {
                issues += ManifestV2ProviderIssue(path, ManifestV2ProviderIssueKind.InvalidName)
                continue
            }
            require(path.joinToString("/").toByteArray().size <= MAX_PATH_BYTES) { "Folder exceeds the Manifest v2 path limit" }
            val file = File(folder, name)
            val id = child.id
            when {
                id.isNullOrEmpty() || id in ancestors ->
                    issues += ManifestV2ProviderIssue(path, ManifestV2ProviderIssueKind.Unavailable)
                child.directory == null ->
                    issues += ManifestV2ProviderIssue(path, ManifestV2ProviderIssueKind.SpecialFile)
                child.directory -> {
                    check(file.mkdir()) { "Could not create local directory" }
                    ancestors.add(id)
                    visit(id, file, path)
                    ancestors.remove(id)
                }
                else -> {
                    try {
                        copyProviderFile(file, child.size, buffer, durable) { openFile(id) }
                    } catch (error: Exception) {
                        check(!file.exists()) { "Could not discard incomplete staged file" }
                        issues += providerFailure(path, error)
                    }
                }
            }
        }
    }

    visit(rootId, destination, emptyList())
    return issues
}

private fun providerFailure(
    relative: List<String>,
    error: Exception,
): ManifestV2ProviderIssue {
    if (error is CancellationException) throw error
    val kind =
        if (error is SecurityException) {
            ManifestV2ProviderIssueKind.PermissionDenied
        } else {
            ManifestV2ProviderIssueKind.Unavailable
        }
    return ManifestV2ProviderIssue(relative, kind)
}

internal suspend fun copyProviderFile(
    target: File,
    size: Long? = null,
    buffer: ByteArray = ByteArray(COPY_BUFFER_BYTES),
    durable: Boolean = true,
    open: () -> InputStream?,
) {
    check(target.createNewFile()) { "Could not create private source file" }
    try {
        checkNotNull(open()) { "Selected item cannot be opened" }.use { input ->
            FileOutputStream(target).use { output ->
                var copied = 0L
                while (true) {
                    currentCoroutineContext().ensureActive()
                    val read = input.read(buffer)
                    if (read < 0) break
                    check(read > 0) { "Source provider made no progress" }
                    copied += read
                    check(size == null || copied <= size) { "Source size changed" }
                    output.write(buffer, 0, read)
                }
                check(size == null || copied == size) { "Source size changed" }
                // Browser drafts are discarded on process death. Closing
                // suffices for readers and avoids a disk barrier per file.
                if (durable) output.fd.sync()
            }
        }
    } catch (error: Throwable) {
        target.delete()
        throw error
    }
}

package dev.envoix.app

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.OpenableColumns
import androidx.documentfile.provider.DocumentFile
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File
import java.util.UUID

data class ManifestV2Source(
    val uri: Uri,
    val directory: Boolean,
    val displayName: String,
)

data class PreparedManifestV2Source(
    val source: ManifestV2Source,
    val localRoot: File,
    val rootItemId: Long,
    val issueCount: Int,
    val canApprovePartial: Boolean,
    val partialApproved: Boolean,
)

internal data class ManifestV2StageResult(
    val root: File,
    val issues: List<ManifestV2ProviderIssue>,
)

/** Android provider adapter. Every content/Photos/Share source is stabilized
 * into a job-owned private root before it enters the canonical Rust job. The
 * source UUID parent lets two same-named roots remain distinct without changing
 * either requested root name. */
internal object ManifestV2SourceStager {
    fun stagingRoot(
        context: Context,
        jobId: String,
        temporaryRoot: File? = null,
    ): File {
        require(providerComponent(jobId) == jobId) { "Invalid transfer job ID" }
        val base = temporaryRoot ?: context.filesDir.resolve("manifest-v2")
        return base.resolve("source-staging/$jobId")
    }

    suspend fun stage(
        context: Context,
        jobId: String,
        source: ManifestV2Source,
        temporaryRoot: File? = null,
    ): ManifestV2StageResult =
        withContext(Dispatchers.IO) {
            val stagingRoot = stagingRoot(context, jobId, temporaryRoot)
            require(providerComponent(source.displayName) != null) { "Source has an unsafe display name" }
            if (temporaryRoot == null) takeReadPermission(context, source.uri)
            val sourceDirectory = stagingRoot.resolve(UUID.randomUUID().toString())
            check(sourceDirectory.mkdirs()) { "Could not create source staging" }
            val root = File(sourceDirectory, source.displayName)
            try {
                val issues =
                    if (source.directory) {
                        check(root.mkdir()) { "Could not create directory staging" }
                        val tree = source.uri
                        stageProviderTree(
                            DocumentsContract.getTreeDocumentId(tree),
                            root,
                            children = { id, limit -> listChildren(context, tree, id, limit) },
                            openFile = { id ->
                                context.contentResolver.openInputStream(DocumentsContract.buildDocumentUriUsingTree(tree, id))
                            },
                        )
                    } else {
                        copyProviderFile(root) { context.contentResolver.openInputStream(source.uri) }
                        emptyList()
                    }
                ManifestV2StageResult(root, issues)
            } catch (error: Throwable) {
                sourceDirectory.deleteRecursively()
                throw error
            }
        }

    fun sourceFromUri(
        context: Context,
        uri: Uri,
        directory: Boolean,
    ): ManifestV2Source {
        val rawName =
            if (directory) {
                DocumentFile.fromTreeUri(context, uri)?.name
            } else {
                context.contentResolver
                    .query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                    ?.use { cursor ->
                        if (cursor.moveToFirst()) cursor.getString(0) else null
                    }
            }
        val name = providerComponent(rawName) ?: if (directory) "Folder" else "File"
        return ManifestV2Source(uri, directory, name)
    }

    fun parsePreparedSnapshot(
        source: ManifestV2Source,
        localRoot: File,
        snapshot: ManifestV2JobSnapshot,
        expectedRootItemId: Long? = null,
    ): PreparedManifestV2Source {
        check(snapshot.selections.isNotEmpty()) { "Native job did not retain the prepared source" }
        val selection =
            expectedRootItemId?.let { expected ->
                snapshot.selections.firstOrNull { it.rootItemId == expected }
            } ?: snapshot.selections.last()
        check(expectedRootItemId == null || selection.rootItemId == expectedRootItemId) {
            "Native job did not retain the reauthorized source"
        }
        return preparedSource(source, localRoot, selection)
    }

    fun preparedSource(
        source: ManifestV2Source,
        localRoot: File,
        selection: ManifestV2JobSelection,
    ): PreparedManifestV2Source =
        PreparedManifestV2Source(
            source = source.copy(displayName = selection.requestedName),
            localRoot = localRoot,
            rootItemId = selection.rootItemId,
            issueCount = selection.issues.size,
            canApprovePartial = canApprovePartial(selection.issues),
            partialApproved = selection.partialApproved,
        )

    fun stagedProviderRoot(
        source: ManifestV2Source,
        staged: ManifestV2StageResult,
        origin: ManifestV2SourceOrigin = ManifestV2SourceOrigin.ContentUri,
    ): ManifestV2StagedProviderRoot =
        ManifestV2StagedProviderRoot(
            path = staged.root.absolutePath,
            requestedName = source.displayName,
            origin = origin,
            issues = staged.issues,
        )

    private fun listChildren(
        context: Context,
        tree: Uri,
        id: String,
        limit: Int,
    ): List<ProviderDocument> {
        val uri = DocumentsContract.buildChildDocumentsUriUsingTree(tree, id)
        val columns =
            arrayOf(
                Document.COLUMN_DOCUMENT_ID,
                Document.COLUMN_DISPLAY_NAME,
                Document.COLUMN_MIME_TYPE,
                Document.COLUMN_SIZE,
            )
        val rows = mutableListOf<ProviderDocument>()
        val cursor = checkNotNull(context.contentResolver.query(uri, columns, null, null, null))
        cursor.use {
            val document = cursor.getColumnIndexOrThrow(Document.COLUMN_DOCUMENT_ID)
            val name = cursor.getColumnIndexOrThrow(Document.COLUMN_DISPLAY_NAME)
            val mime = cursor.getColumnIndexOrThrow(Document.COLUMN_MIME_TYPE)
            val size = cursor.getColumnIndex(Document.COLUMN_SIZE)
            while (rows.size < limit && cursor.moveToNext()) {
                val type = cursor.getString(mime)?.takeIf { it.isNotBlank() }
                val bytes = if (size >= 0 && !cursor.isNull(size)) cursor.getLong(size).takeIf { it >= 0 } else null
                rows +=
                    ProviderDocument(
                        id = cursor.getString(document),
                        name = cursor.getString(name),
                        directory = type?.let { it == Document.MIME_TYPE_DIR },
                        size = bytes,
                    )
            }
            // A cloud provider may expose a nonempty but still incomplete listing.
            val extras = cursor.extras
            check(!extras.getBoolean(DocumentsContract.EXTRA_LOADING) && extras.getString(DocumentsContract.EXTRA_ERROR) == null)
        }
        return rows
    }

    private fun takeReadPermission(
        context: Context,
        uri: Uri,
    ) {
        runCatching {
            context.contentResolver.takePersistableUriPermission(
                uri,
                Intent.FLAG_GRANT_READ_URI_PERMISSION,
            )
        }
    }

    private fun canApprovePartial(issues: List<ManifestV2JobIssue>): Boolean =
        issues.none { issue ->
            issue.relativeComponents.isEmpty() || issue.kind == ManifestV2JobIssueKind.EntryLimit
        }
}

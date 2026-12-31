package dev.envoix.app

import android.system.ErrnoException
import android.system.Os
import android.system.OsConstants
import android.system.StructStat
import java.io.File
import java.io.IOException
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.nio.file.attribute.FileTime

/**
 * Private inputs to one Android publication. Record files while the writer
 * visits them and release only those versions after the native job succeeds.
 */
internal class VerifiedReceiveCopies(
    private val directory: File,
) {
    private val observed = linkedMapOf<File, StructStat>()
    private var untracked = 0

    fun record(source: File) {
        val path = source.toPath()
        check(source != directory && path.startsWith(directory.toPath()) && source.canonicalFile == source) {
            "Verified input left its private receive directory"
        }
        val stat = Os.lstat(source.path)
        check(OsConstants.S_ISDIR(stat.st_mode) || (OsConstants.S_ISREG(stat.st_mode) && stat.st_nlink == 1L)) {
            "Expected a private file or directory"
        }
        if (OsConstants.S_ISDIR(stat.st_mode)) {
            observed[source] = stat
            return
        }
        // Two equal-length writes can share a filesystem clock tick. Give only
        // the private input a distinct mtime so the next write invalidates it.
        val marked =
            try {
                Files.setAttribute(path, "basic:lastModifiedTime", PRIVATE_MTIME, NOFOLLOW_LINKS)
                Os.lstat(source.path)
            } catch (_: IOException) {
                null
            } catch (_: SecurityException) {
                null
            } catch (_: UnsupportedOperationException) {
                null
            }
        if (marked == null || marked.st_mtim.tv_sec != 0L || marked.st_mtim.tv_nsec != 0L) {
            untracked++
            return
        }
        check(marked.st_ino == stat.st_ino && marked.st_dev == stat.st_dev && marked.st_size == stat.st_size) {
            "Private receive input changed before publication"
        }
        observed[source] = marked
    }

    fun release() {
        var retained = untracked
        untracked = 0
        for ((file, before) in observed.entries.toList().asReversed()) {
            try {
                val now = Os.lstat(file.path)
                if (file.canonicalFile == file && sameVersion(before, now)) {
                    // Nonrecursive by design. An unrecorded child keeps its directory alive.
                    Files.deleteIfExists(file.toPath())
                } else {
                    retained++
                }
            } catch (error: ErrnoException) {
                if (error.errno != OsConstants.ENOENT) retained++
            } catch (_: IOException) {
                retained++
            } catch (_: SecurityException) {
                retained++
            }
        }
        observed.clear()
        if (retained > 0) LogStore.append("receive_staging retained=$retained")
    }

    private fun sameVersion(
        before: StructStat,
        now: StructStat,
    ): Boolean {
        if (before.st_dev != now.st_dev || before.st_ino != now.st_ino) return false
        // Removing a directory's own children changes its timestamps.
        if (OsConstants.S_ISDIR(before.st_mode)) return OsConstants.S_ISDIR(now.st_mode)
        return OsConstants.S_ISREG(now.st_mode) &&
            now.st_nlink == 1L &&
            now.st_size == before.st_size &&
            now.st_ctim == before.st_ctim &&
            now.st_mtim == before.st_mtim
    }

    private companion object {
        val PRIVATE_MTIME: FileTime = FileTime.fromMillis(0)
    }
}

package dev.envoix.app

import java.text.Normalizer
import java.util.Locale

/** One provider listing per offer. Exact reservation at publication still checks for late conflicts. */
internal class ManifestV2DestinationNames(
    existing: Collection<String>,
    reserved: Collection<String>,
) {
    private val occupied = existing.mapTo(mutableSetOf(), ::key).also { reserved.mapTo(it, ::key) }
    private val suffixes = mutableMapOf<Pair<String, Boolean>, Int>()

    fun allocate(
        requested: String,
        file: Boolean,
    ): String {
        val name = requireNotNull(providerComponent(requested)) { "Invalid public destination name" }
        val base = key(name)
        if (occupied.add(base)) return name
        // A dotted directory and a file use different suffix positions.
        val group = base to file
        for (suffix in (suffixes[group] ?: 1) until MAX_NAME_ATTEMPTS) {
            val candidate = manifestV2KeepBothName(name, suffix, file)
            if (occupied.add(key(candidate))) {
                suffixes[group] = suffix + 1
                return candidate
            }
        }
        error("Could not allocate a non-conflicting destination name")
    }

    private fun key(name: String): String = Normalizer.normalize(name, Normalizer.Form.NFC).lowercase(Locale.ROOT)

    private companion object {
        const val MAX_NAME_ATTEMPTS = 10_000
    }
}

internal fun manifestV2KeepBothName(
    name: String,
    suffix: Int,
    preserveExtension: Boolean,
): String {
    val marker = " ($suffix)"
    val dot = if (preserveExtension) name.lastIndexOf('.') else -1
    val extension =
        if (dot > 0 && name.substring(dot).toByteArray().size + marker.length <= MANIFEST_V2_COMPONENT_BYTES) {
            name.substring(dot)
        } else {
            ""
        }
    val stem = name.dropLast(extension.length)
    val bytes = stem.toByteArray()
    val limit = MANIFEST_V2_COMPONENT_BYTES - marker.length - extension.toByteArray().size
    if (bytes.size <= limit) return stem + marker + extension
    var end = limit
    // Back up to a UTF-8 code point boundary, including for four-byte characters.
    while (end > 0 && (bytes[end].toInt() and 0xc0) == 0x80) end--
    return String(bytes, 0, end, Charsets.UTF_8) + marker + extension
}

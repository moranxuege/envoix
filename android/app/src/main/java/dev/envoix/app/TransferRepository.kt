package dev.envoix.app

import dev.envoix.app.ffi.envoixDeploymentEndpoints
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/**
 * Single source of truth for transfer state: the [TransferService] mutates it,
 * the UI observes it. A process-wide singleton so both sides share one list
 * without binding the Service to the Activity.
 */
object TransferRepository {
    /** Max lines kept in a transfer's own log (events + routed core lines). */
    const val LOG_CAP = 200

    private val _transfers = MutableStateFlow<List<Transfer>>(emptyList())
    val transfers: StateFlow<List<Transfer>> = _transfers.asStateFlow()

    private var nextId = 1L

    // A card can disappear before a StateFlow collector observes its terminal state.
    private val terminalListeners = mutableMapOf<Long, (Transfer) -> Unit>()

    /** Raise the id floor to clear every persisted record. Called at app start
     *  (before any card can be created): a new card allocated before the
     *  service restores old records must not reuse a persisted id - the new
     *  session would silently overwrite that record on its first persist. */
    @Synchronized
    fun seedNextId(min: Long) {
        nextId = maxOf(nextId, min)
    }

    /** Reserve an id, then publish a Connecting card once its owner accepts it. */
    fun create(
        direction: Direction,
        room: String,
        activityGroupId: String? = null,
        activityGroupLabel: String? = null,
        beforePublish: ((Long) -> Unit)? = null,
        onTerminal: ((Transfer) -> Unit)? = null,
    ): Long {
        val id = synchronized(this) { nextId++ }
        // A room claim can write to disk. Never hold the card lock across it.
        beforePublish?.invoke(id)
        val transfer =
            Transfer(
                id = id,
                direction = direction,
                room = room,
                activityGroupId = activityGroupId,
                activityGroupLabel = activityGroupLabel,
            )
        synchronized(this) {
            if (onTerminal != null) terminalListeners[id] = onTerminal
            _transfers.value = _transfers.value + transfer
        }
        return id
    }

    /** Seed a card with a FIXED id (restoring a persisted record); keeps new
     *  ids from colliding with restored ones. No-op if the id already exists. */
    @Synchronized
    fun restoreCard(
        id: Long,
        direction: Direction,
        room: String,
        qrPayload: String? = null,
        savedUri: String? = null,
        savedName: String? = null,
        savedDestinationLabel: String? = null,
        activityGroupId: String? = null,
        activityGroupLabel: String? = null,
        jobId: String? = null,
        status: Status = Status.Connecting,
    ): Boolean {
        if (_transfers.value.any { it.id == id }) return false
        nextId = maxOf(nextId, id + 1)
        _transfers.value = _transfers.value +
            Transfer(
                id = id,
                direction = direction,
                room = room,
                qrPayload = qrPayload,
                jobId = jobId,
                status = status,
                savedUri = savedUri,
                savedName = savedName,
                savedDestinationLabel = savedDestinationLabel,
                activityGroupId = activityGroupId,
                activityGroupLabel = activityGroupLabel,
            )
        return true
    }

    /**
     * Assign a stable Activity identity without changing the transport room.
     * A higher-level room owner may explicitly replace a provisional identity.
     */
    @Synchronized
    fun assignActivityGroup(
        id: Long,
        groupId: String,
        groupLabel: String?,
        replaceExisting: Boolean = false,
    ): Boolean {
        val normalizedId = groupId.trim()
        require(normalizedId.isNotEmpty()) { "Activity group id is required" }
        val normalizedLabel = groupLabel?.trim()?.takeIf(String::isNotEmpty)
        var matched = false
        _transfers.value =
            _transfers.value.map { transfer ->
                if (transfer.id != id) {
                    transfer
                } else {
                    matched = true
                    transfer.withActivityGroup(normalizedId, normalizedLabel, replaceExisting)
                }
            }
        return matched
    }

    /**
     * Assign by the opaque room reference while the caller still owns that
     * reference. This is used only to bridge synchronous transfer creation to
     * the higher-level room workflow.
     */
    @Synchronized
    fun assignActivityGroupByRoom(
        roomReference: String,
        groupId: String,
        groupLabel: String?,
        replaceExisting: Boolean = false,
    ): Int {
        require(roomReference.isNotBlank()) { "Room reference is required" }
        val normalizedId = groupId.trim()
        require(normalizedId.isNotEmpty()) { "Activity group id is required" }
        val normalizedLabel = groupLabel?.trim()?.takeIf(String::isNotEmpty)
        var matches = 0
        _transfers.value =
            _transfers.value.map { transfer ->
                if (transfer.room != roomReference) {
                    transfer
                } else {
                    matches += 1
                    transfer.withActivityGroup(normalizedId, normalizedLabel, replaceExisting)
                }
            }
        return matches
    }

    fun update(
        id: Long,
        transform: (Transfer) -> Transfer,
    ) {
        val (finished, listener) =
            synchronized(this) {
                val current = _transfers.value
                val index = current.indexOfFirst { it.id == id }
                if (index < 0) return
                val next = transform(current[index])
                val callback = if (next.status.isTerminal) terminalListeners.remove(id) else null
                _transfers.value = current.toMutableList().apply { set(index, next) }
                if (callback == null) return
                next to callback
            }
        listener(finished)
    }

    /** Append an (already compacted) native-core log line to the newest transfer
     *  whose room matches [roomPrefix], so the core's per-transfer logs show up
     *  in that transfer's detail drawer. No-op if no transfer matches. */
    @Synchronized
    fun appendCoreLog(
        roomId: String,
        line: String,
    ): Long? {
        val id =
            _transfers.value
                .filter { Room(it.room).id == roomId }
                .maxByOrNull { it.id }
                ?.id ?: return null
        _transfers.value =
            _transfers.value.map {
                if (it.id == id) it.copy(log = (it.log + line).takeLast(LOG_CAP)) else it
            }
        return id
    }

    @Synchronized
    fun remove(id: Long) {
        terminalListeners.remove(id)
        _transfers.value = _transfers.value.filterNot { it.id == id }
    }

    /** Attempts that still own active native work and therefore require the
     * foreground service. Paused records remain durable without a worker. */
    fun activeCount(): Int = _transfers.value.count { !it.status.isTerminal && it.status != Status.Paused }

    private fun Transfer.withActivityGroup(
        groupId: String,
        groupLabel: String?,
        replaceExisting: Boolean,
    ): Transfer {
        if (!replaceExisting && activityGroupId != null && activityGroupId != groupId) return this
        return copy(
            activityGroupId = groupId,
            activityGroupLabel = groupLabel ?: activityGroupLabel,
        )
    }
}

/** Deployed Envoix broker + relay defaults (overridable in Settings later). */
object Endpoints {
    private val deployment = envoixDeploymentEndpoints()
    val BROKER = deployment.broker
    val RELAY = deployment.relay

    /** Empty until a dedicated diagnostic collector is deployed. */
    const val LOG_SERVER = ""
}

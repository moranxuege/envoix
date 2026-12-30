import Foundation

struct TransferCacheSummary: Equatable {
    var totalBytes: UInt64 = 0
    var protectedBytes: UInt64 = 0

    var removableBytes: UInt64 {
        totalBytes >= protectedBytes ? totalBytes - protectedBytes : 0
    }

    mutating func include(total: UInt64, protected: UInt64) {
        totalBytes = addingClamped(totalBytes, total)
        protectedBytes = addingClamped(protectedBytes, protected)
    }

    private func addingClamped(_ lhs: UInt64, _ rhs: UInt64) -> UInt64 {
        let (sum, overflow) = lhs.addingReportingOverflow(rhs)
        return overflow ? .max : sum
    }
}

/// Sample the queue once so removing an entry cannot separate a job from
/// its source protection. An unreadable queue aborts the entire operation.
struct TransferCacheOwners: Sendable {
    let drafts: Set<UUID>
    let jobs: Set<String>
    let activities: Set<String>

    init(
        outbox: RememberedRoomOutboxStore,
        localDraftIDs: [UUID?] = [],
        localJobIDs: Set<String> = [],
        activityIDs: Set<String> = []
    ) throws {
        let entries = try outbox.entries()
        drafts = Set(entries.compactMap(\.shareDraftID)).union(localDraftIDs.compactMap { $0 })
        jobs = Set(entries.map(\.jobID)).union(localJobIDs)
        activities = activityIDs
    }
}

struct TransferCacheStore {
    private let fileManager: FileManager
    private let receiveStagingRoot: URL
    private let jobsRoot: URL
    private let includeSharedDrafts: Bool

    init(
        fileManager: FileManager = .default,
        applicationSupportDirectory: URL? = nil,
        includeSharedDrafts: Bool = true
    ) throws {
        self.fileManager = fileManager
        self.includeSharedDrafts = includeSharedDrafts
        guard let supportDirectory = applicationSupportDirectory
            ?? fileManager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
        else { throw ShareDraftStoreError.applicationSupportUnavailable }
        receiveStagingRoot = supportDirectory
            .appendingPathComponent("envoix/receive-staging", isDirectory: true)
        jobsRoot = Self.manifestRoot(in: supportDirectory)
            .appendingPathComponent("jobs", isDirectory: true)
    }

    static func manifestRoot(in support: URL) -> URL {
        support.appendingPathComponent("envoix/manifest-v2", isDirectory: true)
    }

    /// A process may exit between saving a snapshot and publishing its queue
    /// entry. Restrict launch recovery to sending, leaving incoming data alone.
    func reconcileSources(protecting owners: TransferCacheOwners, createdBefore: Date) throws {
        try cleanSnapshots(protecting: owners.jobs, createdBefore: createdBefore)
        if includeSharedDrafts {
            try ShareDraftStore.live(fileManager: fileManager).reconcileCache(
                protectingDraftIDs: owners.drafts,
                protectingActivityIDs: owners.activities,
                createdBefore: createdBefore
            )
        }
    }

    func cleanUnprotected(protecting owners: TransferCacheOwners, createdBefore: Date) throws {
        try cleanReceiveStaging(protectingActivityIDs: owners.activities, createdBefore: createdBefore)
        try cleanSnapshots(protecting: owners.jobs, createdBefore: createdBefore)
        if includeSharedDrafts {
            try ShareDraftStore.live(fileManager: fileManager).cleanUnprotected(
                protectingDraftIDs: owners.drafts,
                protectingActivityIDs: owners.activities,
                createdBefore: createdBefore
            )
        }
    }

    func summary(protecting owners: TransferCacheOwners) throws -> TransferCacheSummary {
        var summary = receiveStagingSummary(protectingActivityIDs: owners.activities)
        for (id, url) in try snapshotDirectories() {
            let bytes = directoryByteCount(url)
            summary.include(total: bytes, protected: owners.jobs.contains(id) ? bytes : 0)
        }
        if includeSharedDrafts {
            let share = try ShareDraftStore.live(fileManager: fileManager).cacheSummary(
                protectingDraftIDs: owners.drafts,
                protectingActivityIDs: owners.activities
            )
            summary.include(total: share.totalBytes, protected: share.protectedBytes)
        }
        return summary
    }

    private func cleanSnapshots(protecting jobIDs: Set<String>, createdBefore: Date) throws {
        for (id, url) in try snapshotDirectories() where !jobIDs.contains(id) {
            guard let date = try? url.resourceValues(forKeys: [.creationDateKey]).creationDate,
                  date < createdBefore else { continue }
            try fileManager.removeItem(at: url)
        }
    }

    private func snapshotDirectories() throws -> [(String, URL)] {
        guard fileManager.fileExists(atPath: jobsRoot.path) else { return [] }
        let prefix = "job-"
        let suffix = ".cache"
        return try directories(in: jobsRoot).compactMap { url in
            let name = url.lastPathComponent
            guard name.hasPrefix(prefix), name.hasSuffix(suffix) else { return nil }
            let id = String(name.dropFirst(prefix.count).dropLast(suffix.count))
            guard RememberedRoomOutboxStore.validJobID(id) else { return nil }
            return (id, url)
        }
    }

    private func cleanReceiveStaging(
        protectingActivityIDs: Set<String>,
        createdBefore: Date
    ) throws {
        guard fileManager.fileExists(atPath: receiveStagingRoot.path) else { return }
        for directory in try directories(in: receiveStagingRoot) {
            guard !protectingActivityIDs.contains(directory.lastPathComponent) else { continue }
            let creationDate = try? directory.resourceValues(forKeys: [.creationDateKey]).creationDate
            guard let creationDate, creationDate <= createdBefore else { continue }
            try? fileManager.removeItem(at: directory)
        }
    }

    private func receiveStagingSummary(
        protectingActivityIDs: Set<String>
    ) -> TransferCacheSummary {
        guard fileManager.fileExists(atPath: receiveStagingRoot.path),
              let directories = try? directories(in: receiveStagingRoot) else { return TransferCacheSummary() }
        var summary = TransferCacheSummary()
        for directory in directories {
            let bytes = directoryByteCount(directory)
            summary.include(
                total: bytes,
                protected: protectingActivityIDs.contains(directory.lastPathComponent) ? bytes : 0
            )
        }
        return summary
    }

    private func directories(in root: URL) throws -> [URL] {
        let rootValues = try root.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
        guard rootValues.isDirectory == true, rootValues.isSymbolicLink == false else { return [] }
        return try fileManager.contentsOfDirectory(
            at: root,
            includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey],
            options: [.skipsHiddenFiles]
        ).filter { url in
            let values = try? url.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
            return values?.isDirectory == true && values?.isSymbolicLink == false
        }
    }

    private func directoryByteCount(_ directory: URL) -> UInt64 {
        guard let enumerator = fileManager.enumerator(
            at: directory,
            includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey],
            options: []
        ) else { return 0 }
        var total: UInt64 = 0
        while let url = enumerator.nextObject() as? URL {
            let values = try? url.resourceValues(forKeys: [
                .isRegularFileKey,
                .isSymbolicLinkKey,
                .fileSizeKey,
            ])
            if values?.isSymbolicLink == true {
                enumerator.skipDescendants()
                continue
            }
            guard values?.isRegularFile == true else { continue }
            let bytes = UInt64(max(0, values?.fileSize ?? 0))
            let (sum, overflow) = total.addingReportingOverflow(bytes)
            total = overflow ? .max : sum
        }
        return total
    }
}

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
    private let manifestRoot: URL
    private var jobsRoot: URL { manifestRoot.appendingPathComponent("jobs", isDirectory: true) }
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
        manifestRoot = Self.manifestRoot(in: supportDirectory)
    }

    static func manifestRoot(in support: URL) -> URL {
        support.appendingPathComponent("envoix/manifest-v2", isDirectory: true)
    }

    /// A process may exit between saving a snapshot and publishing its queue
    /// entry. Restrict launch recovery to sending, leaving incoming data alone.
    func reconcileSources(protecting owners: TransferCacheOwners, createdBefore: Date) throws {
        try checkSessionStorage(retire: true)
        try cleanSenderArtifacts(protecting: owners.jobs, createdBefore: createdBefore, includingJobState: true)
        if includeSharedDrafts {
            try ShareDraftStore.live(fileManager: fileManager).reconcileCache(
                protectingDraftIDs: owners.drafts,
                protectingActivityIDs: owners.activities,
                createdBefore: createdBefore
            )
        }
    }

    func cleanUnprotected(protecting owners: TransferCacheOwners, createdBefore: Date) throws {
        try checkSessionStorage()
        try cleanReceiveStaging(protectingActivityIDs: owners.activities, createdBefore: createdBefore)
        try cleanSenderArtifacts(protecting: owners.jobs, createdBefore: createdBefore, includingJobState: false)
        if includeSharedDrafts {
            try ShareDraftStore.live(fileManager: fileManager).cleanUnprotected(
                protectingDraftIDs: owners.drafts,
                protectingActivityIDs: owners.activities,
                createdBefore: createdBefore
            )
        }
    }

    func summary(protecting owners: TransferCacheOwners) throws -> TransferCacheSummary {
        try checkSessionStorage()
        var summary = receiveStagingSummary(protectingActivityIDs: owners.activities)
        for (id, url) in try senderArtifacts(includingJobState: false) {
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

    // Old active-{send,receive}.json requests belonged to temporary rooms.
    // Those credentials expire with the process. Only consume a known header,
    // never resolve its bookmarks, recreate a session or follow embedded paths.
    private struct RetiredSession: Decodable {
        struct Request: Decodable {
            let direction: String
            let mode: String
        }
        static let version = 1
        static let modes = ["manual", "invite", "remembered", "show_manual", "show_invite", "mdns", "room"]
        let schemaVersion: Int
        let request: Request
    }

    private func itemType(_ url: URL) throws -> URLFileResourceType? {
        do {
            return try url.resourceValues(forKeys: [.fileResourceTypeKey]).fileResourceType
        } catch CocoaError.fileReadNoSuchFile {
            return nil
        }
    }

    private func checkSessionStorage(retire: Bool = false) throws {
        for directory in [manifestRoot.deletingLastPathComponent(), manifestRoot, jobsRoot] {
            if let type = try itemType(directory), type != .directory {
                throw CocoaError(.fileReadCorruptFile)
            }
        }
        for direction in ["send", "receive"] {
            let url = manifestRoot.appendingPathComponent("active-\(direction).json")
            guard let type = try itemType(url) else { continue }
            guard retire, type == .regular else { throw CocoaError(.fileReadCorruptFile) }
            let header = try JSONDecoder().decode(RetiredSession.self, from: Data(contentsOf: url))
            guard header.schemaVersion == RetiredSession.version,
                  header.request.direction == direction,
                  RetiredSession.modes.contains(header.request.mode) else {
                throw CocoaError(.fileReadCorruptFile)
            }
            try fileManager.removeItem(at: url)
        }
    }

    /// These five names belong to the sender. Never infer ownership from
    /// paths inside a manifest, or walk the destination and receipt trees.
    private func senderArtifacts(
        includingJobState: Bool,
        for jobIDs: Set<String>? = nil
    ) throws -> [(String, URL)] {
        var artifacts: [(String, URL)] = []
        func children(_ root: URL) throws -> [URL] {
            guard try itemType(root) == .directory else { return [] }
            return try fileManager.contentsOfDirectory(
                at: root,
                includingPropertiesForKeys: [.fileResourceTypeKey, .creationDateKey]
            )
        }
        func collect(
            _ candidates: [URL],
            prefix: String = "",
            suffix: String = "",
            type: URLFileResourceType = .directory
        ) throws {
            // Compare actual directory entries even for a single job. A path
            // lookup on a case-insensitive volume can match a different name.
            for url in candidates {
                let name = url.lastPathComponent
                guard name.hasPrefix(prefix), name.hasSuffix(suffix) else { continue }
                let id = String(name.dropFirst(prefix.count).dropLast(suffix.count))
                if let jobIDs, !jobIDs.contains(id) { continue }
                guard RememberedRoomOutboxStore.validJobID(id), try itemType(url) == type else { continue }
                artifacts.append((id, url))
            }
        }
        let jobs = try children(jobsRoot)
        try collect(jobs, prefix: "job-", suffix: ".cache")
        if includingJobState {
            try collect(children(manifestRoot.appendingPathComponent("sessions")))
            try collect(children(jobsRoot.appendingPathComponent(".envoix-staging")))
            try collect(jobs, prefix: ".job-", suffix: ".tmp", type: .regular)
            try collect(jobs, prefix: "job-", suffix: ".json", type: .regular)
        }
        return artifacts
    }

    func discardSenderArtifacts(jobID: String) throws {
        try discardSenderArtifacts(jobIDs: [jobID])
    }

    func discardSenderArtifacts(jobIDs: Set<String>) throws {
        guard !jobIDs.isEmpty else { return }
        guard jobIDs.allSatisfy(RememberedRoomOutboxStore.validJobID) else {
            throw RememberedRoomOutboxError.invalidRecord
        }
        try checkSessionStorage()
        var firstError: Error?
        for (_, url) in try senderArtifacts(includingJobState: true, for: jobIDs) {
            do {
                try fileManager.removeItem(at: url)
            } catch {
                if firstError == nil { firstError = error }
            }
        }
        if let firstError { throw firstError }
    }

    private func cleanSenderArtifacts(
        protecting jobIDs: Set<String>, createdBefore: Date, includingJobState: Bool
    ) throws {
        for (id, url) in try senderArtifacts(includingJobState: includingJobState) where !jobIDs.contains(id) {
            guard let date = try? url.resourceValues(forKeys: [.creationDateKey]).creationDate,
                  date < createdBefore else { continue }
            try fileManager.removeItem(at: url)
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

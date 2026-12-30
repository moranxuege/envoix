import Foundation
import UniformTypeIdentifiers
import Darwin

struct ShareDraftDescriptor: Codable, Equatable, Identifiable {
    enum MediaKind: String, Codable {
        case file
        case image
        case video
    }

    static let currentSchemaVersion = 2

    let schemaVersion: Int
    let id: UUID
    let createdAtMilliseconds: UInt64
    let items: [ShareDraftItemDescriptor]

    var mediaKind: MediaKind {
        items.count == 1 ? items[0].mediaKind : .file
    }

    var contentTypeIdentifier: String {
        items.count == 1 ? items[0].contentTypeIdentifier : "com.envoix.manifest"
    }

    var fileName: String {
        items.count == 1 ? items[0].fileName : "\(items.count) items"
    }

    var byteCount: UInt64 {
        checkedShareDraftByteCount(items) ?? .max
    }

    var stagedRelativePath: String {
        items.count == 1 ? items[0].stagedRelativePath : ""
    }

    init(
        schemaVersion: Int,
        id: UUID,
        createdAtMilliseconds: UInt64,
        items: [ShareDraftItemDescriptor]
    ) {
        self.schemaVersion = schemaVersion
        self.id = id
        self.createdAtMilliseconds = createdAtMilliseconds
        self.items = items
    }

}

struct ShareDraftItemDescriptor: Codable, Equatable {
    let mediaKind: ShareDraftDescriptor.MediaKind
    let contentTypeIdentifier: String
    let fileName: String
    let byteCount: UInt64
    let stagedRelativePath: String
}

struct ShareDraftStagingItem {
    let sourceURL: URL
    let contentTypeIdentifier: String
    let mediaKind: ShareDraftDescriptor.MediaKind
    let preferredFileName: String?
}

enum ShareDraftFileMaterialization: Equatable {
    case cloned
    case copied
}

/// `COPYFILE_CLONE` asks APFS for a copy-on-write clone and performs a normal
/// copy automatically when cloning is unavailable (for example, cross-volume).
func materializeShareDraftFile(
    at sourceURL: URL,
    to destinationURL: URL
) throws -> ShareDraftFileMaterialization {
    guard let state = copyfile_state_alloc() else {
        throw NSError(domain: NSPOSIXErrorDomain, code: Int(ENOMEM))
    }
    defer { copyfile_state_free(state) }

    guard copyfile(
        sourceURL.path,
        destinationURL.path,
        state,
        copyfile_flags_t(COPYFILE_CLONE)
    ) == 0 else {
        let errorCode = errno
        throw NSError(
            domain: NSPOSIXErrorDomain,
            code: Int(errorCode),
            userInfo: [NSFilePathErrorKey: destinationURL.path]
        )
    }

    var wasCloned = false
    _ = copyfile_state_get(state, UInt32(COPYFILE_STATE_WAS_CLONED), &wasCloned)
    return wasCloned ? .cloned : .copied
}

struct ShareProviderSelection: Equatable {
    let typeIdentifier: String
    let mediaKind: ShareDraftDescriptor.MediaKind

    var loadsFileURL: Bool {
        UTType(typeIdentifier)?.conforms(to: .fileURL) == true
    }
}

enum ShareProviderSelectionError: Error, Equatable {
    case livePhotoUnsupported
    case folderUnsupported
    case unsupportedItem
}

func shareProviderSelection(for provider: NSItemProvider) throws -> ShareProviderSelection {
    let types = provider.registeredTypeIdentifiers.compactMap { identifier in
        UTType(identifier).map { (identifier, $0) }
    }
    if types.contains(where: { $0.1.conforms(to: .livePhoto) }) {
        throw ShareProviderSelectionError.livePhotoUnsupported
    }
    if types.contains(where: { $0.1.conforms(to: .directory) }) {
        throw ShareProviderSelectionError.folderUnsupported
    }
    if let movie = types.first(where: { $0.1.conforms(to: .movie) }) {
        return ShareProviderSelection(typeIdentifier: movie.0, mediaKind: .video)
    }
    if let image = types.first(where: { $0.1.conforms(to: .image) }) {
        return ShareProviderSelection(typeIdentifier: image.0, mediaKind: .image)
    }
    if let file = types.first(where: {
        $0.1.conforms(to: .data)
            && !$0.1.conforms(to: .text)
            && !$0.1.conforms(to: .url)
    }) ?? types.first(where: {
        $0.1.conforms(to: .item) && !$0.1.conforms(to: .url)
    }) {
        return ShareProviderSelection(typeIdentifier: file.0, mediaKind: .file)
    }
    if let fileURL = types.first(where: { $0.1.conforms(to: .fileURL) }) {
        return ShareProviderSelection(typeIdentifier: fileURL.0, mediaKind: .file)
    }
    throw ShareProviderSelectionError.unsupportedItem
}

func sharedFileURL(fromProviderItem item: NSSecureCoding?) -> URL? {
    if let url = item as? URL, url.isFileURL {
        return url
    }
    if let string = item as? String,
       let url = URL(string: string),
       url.isFileURL {
        return url
    }
    guard let data = item as? Data,
          let propertyList = try? PropertyListSerialization.propertyList(
              from: data,
              options: [],
              format: nil
          ),
          let values = propertyList as? [Any],
          let string = values.first as? String,
          let url = URL(string: string),
          url.isFileURL else { return nil }
    return url
}

struct ShareDraft: Equatable {
    let descriptor: ShareDraftDescriptor
    let fileURLs: [URL]
}

private func checkedShareDraftByteCount(_ items: [ShareDraftItemDescriptor]) -> UInt64? {
    var total: UInt64 = 0
    for item in items {
        let (next, overflow) = total.addingReportingOverflow(item.byteCount)
        guard !overflow else { return nil }
        total = next
    }
    return total
}

enum ShareDraftLink {
    static func url(for id: UUID) -> URL {
        URL(string: "envoix://share/\(id.uuidString)")!
    }

    static func draftID(from url: URL) -> UUID? {
        guard url.scheme?.lowercased() == "envoix",
              url.host?.lowercased() == "share",
              url.user == nil,
              url.password == nil,
              url.port == nil,
              url.query == nil,
              url.fragment == nil else { return nil }
        let components = url.path.split(separator: "/", omittingEmptySubsequences: true)
        guard components.count == 1 else { return nil }
        return UUID(uuidString: String(components[0]))
    }
}

enum ShareDraftStoreError: LocalizedError, Equatable {
    case appGroupUnavailable
    case applicationSupportUnavailable
    case itemCountExceeded(limit: Int)
    case sourceIsNotRegularFile
    case sourceIsUnreadable
    case insufficientStorage(requiredBytes: UInt64, availableBytes: UInt64?)
    case invalidDraft
    case draftNotFound
    case draftUnavailable

    var errorDescription: String? {
        switch self {
        case .appGroupUnavailable:
            return "The Envoix shared container is unavailable."
        case .applicationSupportUnavailable:
            return "The Envoix application support directory is unavailable."
        case let .itemCountExceeded(limit):
            return "Select between 1 and \(limit) items."
        case .sourceIsNotRegularFile:
            return "Envoix Share accepts regular files. Open folders from the main app instead."
        case .sourceIsUnreadable:
            return "The shared item could not be read. Wait for it to download, then try again."
        case let .insufficientStorage(requiredBytes, availableBytes):
            let required = ByteCountFormatter.string(
                fromByteCount: Int64(clamping: requiredBytes),
                countStyle: .file
            )
            if let availableBytes {
                let available = ByteCountFormatter.string(
                    fromByteCount: Int64(clamping: availableBytes),
                    countStyle: .file
                )
                return "Envoix needs \(required) of temporary space, but only \(available) is available."
            }
            return "Envoix needs \(required) of temporary space, but the device does not have enough free storage."
        case .invalidDraft:
            return "The shared item is incomplete or invalid. Share it again."
        case .draftUnavailable:
            return "This share is temporarily unavailable. Try again when the device is unlocked."
        case .draftNotFound:
            return "The shared item is no longer available. Share it again."
        }
    }
}

struct ShareDraftStore {
    static let appGroupIdentifier = "group.com.envoix.app.shared"
    static let defaultTimeToLive: TimeInterval = 24 * 60 * 60
    /// Share intake follows the Manifest protocol's entry-count boundary. This
    /// is a protocol compatibility limit, not a staging-space quota.
    static let maxItemCount = 10_000

    private static let directoryName = "ShareDrafts"
    fileprivate static let descriptorFileName = "draft.json"
    fileprivate static let pendingFileName = "pending.json"
    private static let claimFileName = "claim.json"
    fileprivate static let payloadDirectoryName = "payload"

    fileprivate struct PendingDraft: Codable {
        let id: UUID
    }

    struct Claim: Codable, Equatable {
        let activityID: String?
        let claimedAtMilliseconds: UInt64
    }

    struct CacheSummary: Equatable {
        var totalBytes: UInt64 = 0
        var protectedBytes: UInt64 = 0

        var removableBytes: UInt64 {
            totalBytes >= protectedBytes ? totalBytes - protectedBytes : 0
        }
    }

    private let rootDirectory: URL
    private let fileManager: FileManager
    private let timeToLive: TimeInterval
    private let now: () -> Date
    private let availableCapacity: (URL) -> Int64?

    init(
        rootDirectory: URL,
        fileManager: FileManager = .default,
        timeToLive: TimeInterval = Self.defaultTimeToLive,
        now: @escaping () -> Date = Date.init,
        availableCapacity: @escaping (URL) -> Int64? = Self.availableCapacityForImportantUsage
    ) {
        self.rootDirectory = rootDirectory.standardizedFileURL
        self.fileManager = fileManager
        self.timeToLive = timeToLive
        self.now = now
        self.availableCapacity = availableCapacity
    }

    static func live(fileManager: FileManager = .default) throws -> ShareDraftStore {
        #if os(macOS)
        guard let container = fileManager.urls(
            for: .applicationSupportDirectory,
            in: .userDomainMask
        ).first else {
            throw ShareDraftStoreError.applicationSupportUnavailable
        }
        let root = container
            .appendingPathComponent("envoix", isDirectory: true)
            .appendingPathComponent(directoryName, isDirectory: true)
        #else
        guard let container = fileManager.containerURL(
            forSecurityApplicationGroupIdentifier: appGroupIdentifier
        ) else {
            throw ShareDraftStoreError.appGroupUnavailable
        }
        let root = container.appendingPathComponent(directoryName, isDirectory: true)
        #endif
        return ShareDraftStore(
            rootDirectory: root,
            fileManager: fileManager
        )
    }

    @discardableResult
    func stage(
        sourceURL: URL,
        contentTypeIdentifier: String,
        mediaKind: ShareDraftDescriptor.MediaKind,
        preferredFileName: String? = nil
    ) throws -> ShareDraft {
        try stage(items: [
            ShareDraftStagingItem(
                sourceURL: sourceURL,
                contentTypeIdentifier: contentTypeIdentifier,
                mediaKind: mediaKind,
                preferredFileName: preferredFileName
            )
        ])
    }

    @discardableResult
    func stage(
        data: Data,
        contentTypeIdentifier: String,
        mediaKind: ShareDraftDescriptor.MediaKind,
        preferredFileName: String
    ) throws -> ShareDraft {
        let staging = try beginStaging(expectedItemCount: 1)
        do {
            try staging.append(
                data: data,
                contentTypeIdentifier: contentTypeIdentifier,
                mediaKind: mediaKind,
                preferredFileName: preferredFileName
            )
            return try staging.finalize()
        } catch {
            staging.cancel()
            throw error
        }
    }

    @discardableResult
    func stage(items: [ShareDraftStagingItem]) throws -> ShareDraft {
        guard !items.isEmpty, items.count <= Self.maxItemCount else {
            throw ShareDraftStoreError.itemCountExceeded(limit: Self.maxItemCount)
        }
        let staging = try beginStaging(expectedItemCount: items.count)
        do {
            for item in items {
                try staging.append(item)
            }
            return try staging.finalize()
        } catch {
            staging.cancel()
            throw error
        }
    }

    func beginStaging(expectedItemCount: Int) throws -> ShareDraftStagingSession {
        guard (1...Self.maxItemCount).contains(expectedItemCount) else {
            throw ShareDraftStoreError.itemCountExceeded(limit: Self.maxItemCount)
        }
        try prepareRootDirectory()
        try cleanupExpired()
        return try ShareDraftStagingSession(
            rootDirectory: rootDirectory,
            fileManager: fileManager,
            expectedItemCount: expectedItemCount,
            createdAt: now(),
            availableCapacity: availableCapacity
        )
    }

    private func recordData(at url: URL) throws -> Data {
        do {
            return try Data(contentsOf: url)
        } catch CocoaError.fileReadNoSuchFile {
            throw ShareDraftStoreError.draftNotFound
        } catch {
            // Protected data may be temporarily unreadable while locked.
            throw ShareDraftStoreError.draftUnavailable
        }
    }

    func load(id: UUID) throws -> ShareDraft {
        let data = try recordData(at: descriptorURL(for: id))
        let descriptor: ShareDraftDescriptor
        do {
            descriptor = try JSONDecoder().decode(ShareDraftDescriptor.self, from: data)
        } catch {
            throw ShareDraftStoreError.invalidDraft
        }
        guard descriptor.schemaVersion == ShareDraftDescriptor.currentSchemaVersion,
              descriptor.id == id,
              !descriptor.items.isEmpty,
              descriptor.items.count <= Self.maxItemCount,
              checkedShareDraftByteCount(descriptor.items) != nil else {
            throw ShareDraftStoreError.invalidDraft
        }

        var payloadURLs: [URL] = []
        var seenPaths = Set<String>()
        payloadURLs.reserveCapacity(descriptor.items.count)
        for item in descriptor.items {
            let expectedRelativePath = "\(id.uuidString)/\(Self.payloadDirectoryName)/\(item.fileName)"
            guard item.fileName == safeFileName(item.fileName),
                  !item.contentTypeIdentifier.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                  item.stagedRelativePath == expectedRelativePath,
                  seenPaths.insert(normalizedFileName(item.stagedRelativePath)).inserted,
                  let payloadURL = containedURL(for: item.stagedRelativePath) else {
                throw ShareDraftStoreError.invalidDraft
            }

            let values: URLResourceValues
            do {
                values = try payloadURL.resourceValues(forKeys: [
                    .isRegularFileKey,
                    .isSymbolicLinkKey,
                    .fileSizeKey,
                ])
            } catch CocoaError.fileReadNoSuchFile {
                throw ShareDraftStoreError.invalidDraft
            } catch {
                throw ShareDraftStoreError.draftUnavailable
            }
            guard values.isRegularFile == true,
                  values.isSymbolicLink != true,
                  UInt64(max(0, values.fileSize ?? 0)) == item.byteCount else {
                throw ShareDraftStoreError.invalidDraft
            }
            payloadURLs.append(payloadURL)
        }
        return ShareDraft(descriptor: descriptor, fileURLs: payloadURLs)
    }

    func discard(id: UUID) throws {
        let directory = rootDirectory.appendingPathComponent(id.uuidString, isDirectory: true)
        if fileManager.fileExists(atPath: directory.path) {
            try fileManager.removeItem(at: directory)
        }
        clearPending(ifMatching: id)
    }

    func pending(preferredID: UUID? = nil) throws -> ShareDraft? {
        if let preferredID {
            return try load(id: preferredID)
        }
        let data: Data
        do {
            data = try recordData(at: pendingURL)
        } catch ShareDraftStoreError.draftNotFound {
            return nil
        }
        guard let pending = try? JSONDecoder().decode(PendingDraft.self, from: data) else {
            if (try? Data(contentsOf: pendingURL)) == data {
                try? fileManager.removeItem(at: pendingURL)
            }
            throw ShareDraftStoreError.invalidDraft
        }
        do {
            return try load(id: pending.id)
        } catch let error as ShareDraftStoreError where error == .draftNotFound || error == .invalidDraft {
            clearPending(ifMatching: pending.id)
            throw error
        }
    }

    func acknowledgePending(id: UUID) {
        clearPending(ifMatching: id)
    }

    func claim(id: UUID, activityID: String? = nil) throws {
        _ = try load(id: id)
        let normalizedActivityID = activityID?.trimmingCharacters(in: .whitespacesAndNewlines)
        let claim = Claim(
            activityID: normalizedActivityID?.isEmpty == false ? normalizedActivityID : nil,
            claimedAtMilliseconds: UInt64(max(0, now().timeIntervalSince1970 * 1_000))
        )
        try JSONEncoder().encode(claim).write(
            to: claimURL(for: id),
            options: [.atomic, .completeFileProtectionUnlessOpen]
        )
    }

    func bindClaim(id: UUID, activityID: String) throws {
        guard !activityID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw ShareDraftStoreError.invalidDraft
        }
        try claim(id: id, activityID: activityID)
    }

    func claimPending(preferredID: UUID? = nil) throws -> ShareDraft? {
        guard let draft = try pending(preferredID: preferredID) else { return nil }
        try claim(id: draft.descriptor.id)
        acknowledgePending(id: draft.descriptor.id)
        return draft
    }

    /// The extension cannot inspect the host's private queue. A claim without
    /// an activity can still belong to a queued send, even after the draft TTL.
    func cleanupExpired() throws {
        guard fileManager.fileExists(atPath: rootDirectory.path) else { return }
        let cutoff = now().addingTimeInterval(-timeToLive)
        for directory in try draftDirectories() {
            guard let id = UUID(uuidString: directory.lastPathComponent),
                  !fileManager.fileExists(atPath: claimURL(for: id).path) else { continue }
            let created = descriptorCreationDate(in: directory)
                ?? (try? directory.resourceValues(forKeys: [.creationDateKey]).creationDate)
            guard let created, created < cutoff else { continue }
            try? discard(id: id)
        }
    }

    /// Removes orphaned activity-bound drafts immediately and applies the TTL
    /// to unbound drafts. Active, paused, and retryable activities are supplied
    /// by the host app and are never removed here.
    func reconcileCache(
        protectingDraftIDs: Set<UUID>,
        protectingActivityIDs: Set<String>,
        createdBefore: Date = .distantFuture
    ) throws {
        try removeUnprotected(
            protectingDraftIDs: protectingDraftIDs,
            protectingActivityIDs: protectingActivityIDs,
            createdBefore: createdBefore,
            unboundBefore: now().addingTimeInterval(-timeToLive)
        )
    }

    /// Manual cleanup may also clear an unclaimed pending share.
    func cleanUnprotected(
        protectingDraftIDs: Set<UUID>,
        protectingActivityIDs: Set<String>,
        createdBefore: Date = .distantFuture
    ) throws {
        try removeUnprotected(
            protectingDraftIDs: protectingDraftIDs,
            protectingActivityIDs: protectingActivityIDs,
            createdBefore: createdBefore,
            unboundBefore: .distantFuture
        )
    }

    private func removeUnprotected(
        protectingDraftIDs: Set<UUID>,
        protectingActivityIDs: Set<String>,
        createdBefore: Date,
        unboundBefore: Date
    ) throws {
        guard fileManager.fileExists(atPath: rootDirectory.path) else { return }
        for directory in try draftDirectories() {
            guard let id = UUID(uuidString: directory.lastPathComponent),
                  !protectingDraftIDs.contains(id),
                  let created = descriptorCreationDate(in: directory),
                  created <= createdBefore else { continue }

            // A new claim can appear after the host captured its owner list.
            let claim = claim(in: directory)
            if let claim {
                let claimed = Date(timeIntervalSince1970: TimeInterval(claim.claimedAtMilliseconds) / 1_000)
                guard claimed <= createdBefore,
                      claim.activityID.map(protectingActivityIDs.contains) != true else { continue }
            }
            if claim?.activityID?.isEmpty == false || created < unboundBefore {
                try? discard(id: id)
            }
        }
    }

    func cacheSummary(
        protectingDraftIDs: Set<UUID>,
        protectingActivityIDs: Set<String>
    ) throws -> CacheSummary {
        guard fileManager.fileExists(atPath: rootDirectory.path) else { return CacheSummary() }
        var summary = CacheSummary()
        for directory in try draftDirectories() {
            guard let id = UUID(uuidString: directory.lastPathComponent) else { continue }
            let bytes = directoryByteCount(directory)
            summary.totalBytes = addingClamped(summary.totalBytes, bytes)
            let claim = claim(in: directory)
            if protectingDraftIDs.contains(id)
                || claim?.activityID.map(protectingActivityIDs.contains) == true {
                summary.protectedBytes = addingClamped(summary.protectedBytes, bytes)
            }
        }
        return summary
    }

    func claimedDraftsByActivityID() throws -> [String: UUID] {
        guard fileManager.fileExists(atPath: rootDirectory.path) else { return [:] }
        var claims: [String: UUID] = [:]
        for directory in try draftDirectories() {
            guard let id = UUID(uuidString: directory.lastPathComponent),
                  let activityID = claim(in: directory)?.activityID,
                  !activityID.isEmpty else { continue }
            claims[activityID] = id
        }
        return claims
    }

    private func prepareRootDirectory() throws {
        let existed = fileManager.fileExists(atPath: rootDirectory.path)
        try fileManager.createDirectory(at: rootDirectory, withIntermediateDirectories: true)
        #if os(macOS)
        if !existed {
            try fileManager.setAttributes(
                [.posixPermissions: 0o700],
                ofItemAtPath: rootDirectory.path
            )
        }
        #endif
    }

    private func draftDirectories() throws -> [URL] {
        try fileManager.contentsOfDirectory(
            at: rootDirectory,
            includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey],
            options: [.skipsHiddenFiles]
        ).filter { directory in
            guard let id = UUID(uuidString: directory.lastPathComponent),
                  id.uuidString == directory.lastPathComponent else { return false }
            let values = try? directory.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
            return values?.isDirectory == true && values?.isSymbolicLink == false
        }
    }

    private func directoryByteCount(_ directory: URL) -> UInt64 {
        var total: UInt64 = 0
        guard let enumerator = fileManager.enumerator(
            at: directory,
            includingPropertiesForKeys: [.isRegularFileKey, .isSymbolicLinkKey, .fileSizeKey],
            options: []
        ) else { return 0 }
        while let fileURL = enumerator.nextObject() as? URL {
            let values = try? fileURL.resourceValues(forKeys: [
                .isRegularFileKey,
                .isSymbolicLinkKey,
                .fileSizeKey,
            ])
            if values?.isSymbolicLink == true {
                enumerator.skipDescendants()
                continue
            }
            guard values?.isRegularFile == true else { continue }
            total = addingClamped(total, UInt64(max(0, values?.fileSize ?? 0)))
        }
        return total
    }

    private func addingClamped(_ lhs: UInt64, _ rhs: UInt64) -> UInt64 {
        let (sum, overflow) = lhs.addingReportingOverflow(rhs)
        return overflow ? .max : sum
    }

    private func descriptorCreationDate(in directory: URL) -> Date? {
        let descriptorURL = directory.appendingPathComponent(Self.descriptorFileName)
        guard let data = try? Data(contentsOf: descriptorURL),
              let descriptor = try? JSONDecoder().decode(ShareDraftDescriptor.self, from: data) else {
            return nil
        }
        return Date(timeIntervalSince1970: TimeInterval(descriptor.createdAtMilliseconds) / 1_000)
    }

    private func descriptorURL(for id: UUID) -> URL {
        rootDirectory
            .appendingPathComponent(id.uuidString, isDirectory: true)
            .appendingPathComponent(Self.descriptorFileName, isDirectory: false)
    }

    private func claimURL(for id: UUID) -> URL {
        rootDirectory
            .appendingPathComponent(id.uuidString, isDirectory: true)
            .appendingPathComponent(Self.claimFileName, isDirectory: false)
    }

    private func claim(in directory: URL) -> Claim? {
        let url = directory.appendingPathComponent(Self.claimFileName, isDirectory: false)
        guard let data = try? Data(contentsOf: url) else { return nil }
        return try? JSONDecoder().decode(Claim.self, from: data)
    }

    private var pendingURL: URL {
        rootDirectory.appendingPathComponent(Self.pendingFileName, isDirectory: false)
    }

    private func clearPending(ifMatching id: UUID) {
        guard let data = try? Data(contentsOf: pendingURL),
              let pending = try? JSONDecoder().decode(PendingDraft.self, from: data),
              pending.id == id else { return }
        try? fileManager.removeItem(at: pendingURL)
    }

    private func containedURL(for relativePath: String) -> URL? {
        guard !relativePath.isEmpty, !relativePath.hasPrefix("/") else { return nil }
        let candidate = rootDirectory.appendingPathComponent(relativePath).standardizedFileURL
        let rootPath = rootDirectory.standardizedFileURL.path + "/"
        guard candidate.path.hasPrefix(rootPath) else { return nil }
        return candidate
    }

    private func safeFileName(_ candidate: String) -> String {
        let trimmed = candidate.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed != ".", trimmed != ".." else {
            return "Shared Item"
        }
        return trimmed.replacingOccurrences(of: "/", with: "-")
    }

    private func normalizedFileName(_ value: String) -> String {
        value.precomposedStringWithCanonicalMapping.lowercased()
    }

    private static func availableCapacityForImportantUsage(at url: URL) -> Int64? {
        try? url.resourceValues(forKeys: [
            .volumeAvailableCapacityForImportantUsageKey,
        ]).volumeAvailableCapacityForImportantUsage
    }
}

/// Incremental staging keeps each `NSItemProvider` file representation alive
/// only for the duration of one direct copy into the App Group. This avoids the
/// previous scratch-directory copy followed by a second App Group copy.
final class ShareDraftStagingSession {
    private enum State {
        case active
        case cancelled
        case finalized
    }

    private let lock = NSLock()
    private let rootDirectory: URL
    private let draftDirectory: URL
    private let payloadDirectory: URL
    private let fileManager: FileManager
    private let expectedItemCount: Int
    private let createdAtMilliseconds: UInt64
    private let availableCapacity: (URL) -> Int64?
    private(set) var id: UUID

    private var state = State.active
    private var operationInFlight = false
    private var usedNames = Set<String>()
    private var descriptors: [ShareDraftItemDescriptor] = []
    private var payloadURLs: [URL] = []

    init(
        rootDirectory: URL,
        fileManager: FileManager,
        expectedItemCount: Int,
        createdAt: Date,
        availableCapacity: @escaping (URL) -> Int64?
    ) throws {
        let id = UUID()
        self.id = id
        self.rootDirectory = rootDirectory
        self.fileManager = fileManager
        self.expectedItemCount = expectedItemCount
        self.createdAtMilliseconds = UInt64(max(0, createdAt.timeIntervalSince1970 * 1_000))
        self.availableCapacity = availableCapacity
        draftDirectory = rootDirectory.appendingPathComponent(id.uuidString, isDirectory: true)
        payloadDirectory = draftDirectory.appendingPathComponent(
            ShareDraftStore.payloadDirectoryName,
            isDirectory: true
        )
        do {
            try fileManager.createDirectory(at: draftDirectory, withIntermediateDirectories: false)
            try fileManager.createDirectory(at: payloadDirectory, withIntermediateDirectories: false)
        } catch {
            try? fileManager.removeItem(at: draftDirectory)
            throw error
        }
    }

    deinit {
        cancel()
    }

    func append(_ item: ShareDraftStagingItem) throws {
        try beginOperation()
        do {
            guard !item.contentTypeIdentifier.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                throw ShareDraftStoreError.invalidDraft
            }
            let sourceValues: URLResourceValues
            do {
                sourceValues = try item.sourceURL.resourceValues(forKeys: [
                    .isRegularFileKey,
                    .isSymbolicLinkKey,
                    .fileSizeKey,
                ])
            } catch {
                throw ShareDraftStoreError.sourceIsUnreadable
            }
            guard sourceValues.isRegularFile == true, sourceValues.isSymbolicLink != true else {
                throw ShareDraftStoreError.sourceIsNotRegularFile
            }
            guard fileManager.isReadableFile(atPath: item.sourceURL.path) else {
                throw ShareDraftStoreError.sourceIsUnreadable
            }

            let byteCount = UInt64(max(0, sourceValues.fileSize ?? 0))
            if let available = availableCapacity(payloadDirectory),
               available >= 0,
               UInt64(available) < byteCount {
                throw ShareDraftStoreError.insufficientStorage(
                    requiredBytes: byteCount,
                    availableBytes: UInt64(available)
                )
            }

            let fileName = uniqueFileName(
                item.preferredFileName ?? item.sourceURL.lastPathComponent
            )
            let payloadURL = payloadDirectory.appendingPathComponent(fileName, isDirectory: false)
            do {
                _ = try materializeShareDraftFile(at: item.sourceURL, to: payloadURL)
            } catch {
                throw normalizedCopyError(error, requiredBytes: byteCount)
            }
            #if os(iOS)
            try fileManager.setAttributes(
                [.protectionKey: FileProtectionType.completeUnlessOpen],
                ofItemAtPath: payloadURL.path
            )
            #endif
            let copiedValues = try payloadURL.resourceValues(forKeys: [
                .isRegularFileKey,
                .isSymbolicLinkKey,
                .fileSizeKey,
            ])
            guard copiedValues.isRegularFile == true,
                  copiedValues.isSymbolicLink != true,
                  UInt64(max(0, copiedValues.fileSize ?? 0)) == byteCount else {
                throw ShareDraftStoreError.invalidDraft
            }

            try finishAppend(
                descriptor: ShareDraftItemDescriptor(
                    mediaKind: item.mediaKind,
                    contentTypeIdentifier: item.contentTypeIdentifier,
                    fileName: fileName,
                    byteCount: byteCount,
                    stagedRelativePath: "\(id.uuidString)/\(ShareDraftStore.payloadDirectoryName)/\(fileName)"
                ),
                payloadURL: payloadURL
            )
        } catch {
            failOperation()
            throw error
        }
    }

    func append(
        data: Data,
        contentTypeIdentifier: String,
        mediaKind: ShareDraftDescriptor.MediaKind,
        preferredFileName: String
    ) throws {
        try beginOperation()
        do {
            guard !data.isEmpty,
                  !contentTypeIdentifier.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
                throw ShareDraftStoreError.invalidDraft
            }
            let byteCount = UInt64(data.count)
            if let available = availableCapacity(payloadDirectory),
               available >= 0,
               UInt64(available) < byteCount {
                throw ShareDraftStoreError.insufficientStorage(
                    requiredBytes: byteCount,
                    availableBytes: UInt64(available)
                )
            }

            let fileName = uniqueFileName(preferredFileName)
            let payloadURL = payloadDirectory.appendingPathComponent(fileName, isDirectory: false)
            do {
                try data.write(
                    to: payloadURL,
                    options: [.atomic, .completeFileProtectionUnlessOpen]
                )
            } catch {
                throw normalizedCopyError(error, requiredBytes: byteCount)
            }
            let writtenValues = try payloadURL.resourceValues(forKeys: [
                .isRegularFileKey,
                .isSymbolicLinkKey,
                .fileSizeKey,
            ])
            guard writtenValues.isRegularFile == true,
                  writtenValues.isSymbolicLink != true,
                  UInt64(max(0, writtenValues.fileSize ?? 0)) == byteCount else {
                throw ShareDraftStoreError.invalidDraft
            }
            try finishAppend(
                descriptor: ShareDraftItemDescriptor(
                    mediaKind: mediaKind,
                    contentTypeIdentifier: contentTypeIdentifier,
                    fileName: fileName,
                    byteCount: byteCount,
                    stagedRelativePath: "\(id.uuidString)/\(ShareDraftStore.payloadDirectoryName)/\(fileName)"
                ),
                payloadURL: payloadURL
            )
        } catch {
            failOperation()
            throw error
        }
    }

    func finalize() throws -> ShareDraft {
        try beginFinalization()
        let descriptor = ShareDraftDescriptor(
            schemaVersion: ShareDraftDescriptor.currentSchemaVersion,
            id: id,
            createdAtMilliseconds: createdAtMilliseconds,
            items: descriptors
        )
        do {
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.sortedKeys]
            try encoder.encode(descriptor).write(
                to: draftDirectory.appendingPathComponent(ShareDraftStore.descriptorFileName),
                options: [.atomic, .completeFileProtectionUnlessOpen]
            )
            try JSONEncoder().encode(ShareDraftStore.PendingDraft(id: id)).write(
                to: rootDirectory.appendingPathComponent(ShareDraftStore.pendingFileName),
                options: [.atomic, .completeFileProtectionUnlessOpen]
            )

            lock.lock()
            let wasCancelled = state == .cancelled
            if !wasCancelled {
                state = .finalized
            }
            operationInFlight = false
            lock.unlock()
            if wasCancelled {
                try? fileManager.removeItem(at: draftDirectory)
                clearPendingIfMatching()
                throw CancellationError()
            }
            return ShareDraft(descriptor: descriptor, fileURLs: payloadURLs)
        } catch {
            failOperation()
            throw error
        }
    }

    func cancel() {
        lock.lock()
        guard state == .active else {
            lock.unlock()
            return
        }
        state = .cancelled
        let removeNow = !operationInFlight
        lock.unlock()
        if removeNow {
            try? fileManager.removeItem(at: draftDirectory)
            clearPendingIfMatching()
        }
    }

    private func beginOperation() throws {
        lock.lock()
        defer { lock.unlock() }
        guard state == .active,
              !operationInFlight,
              descriptors.count < expectedItemCount else {
            throw CancellationError()
        }
        operationInFlight = true
    }

    private func finishAppend(
        descriptor: ShareDraftItemDescriptor,
        payloadURL: URL
    ) throws {
        lock.lock()
        let wasCancelled = state == .cancelled
        if !wasCancelled {
            descriptors.append(descriptor)
            payloadURLs.append(payloadURL)
        }
        operationInFlight = false
        lock.unlock()
        if wasCancelled {
            try? fileManager.removeItem(at: draftDirectory)
            clearPendingIfMatching()
            throw CancellationError()
        }
    }

    private func beginFinalization() throws {
        lock.lock()
        defer { lock.unlock() }
        guard state == .active,
              !operationInFlight,
              descriptors.count == expectedItemCount else {
            throw ShareDraftStoreError.invalidDraft
        }
        operationInFlight = true
    }

    private func failOperation() {
        lock.lock()
        if state == .active {
            state = .cancelled
        }
        operationInFlight = false
        lock.unlock()
        try? fileManager.removeItem(at: draftDirectory)
        clearPendingIfMatching()
    }

    private func uniqueFileName(_ candidate: String) -> String {
        let safeName = safeFileName(candidate)
        if usedNames.insert(normalizedFileName(safeName)).inserted {
            return safeName
        }
        let path = safeName as NSString
        let pathExtension = path.pathExtension
        let stem = path.deletingPathExtension
        for suffix in 2...(ShareDraftStore.maxItemCount + 1) {
            let fileName = pathExtension.isEmpty
                ? "\(stem) (\(suffix))"
                : "\(stem) (\(suffix)).\(pathExtension)"
            if usedNames.insert(normalizedFileName(fileName)).inserted {
                return fileName
            }
        }
        return "\(UUID().uuidString)-\(safeName)"
    }

    private func safeFileName(_ candidate: String) -> String {
        let trimmed = candidate.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed != ".", trimmed != ".." else {
            return "Shared Item"
        }
        return trimmed.replacingOccurrences(of: "/", with: "-")
    }

    private func normalizedFileName(_ value: String) -> String {
        value.precomposedStringWithCanonicalMapping.lowercased()
    }

    private func normalizedCopyError(_ error: Error, requiredBytes: UInt64) -> Error {
        let nsError = error as NSError
        let isOutOfSpace = (nsError.domain == NSCocoaErrorDomain
                && nsError.code == CocoaError.fileWriteOutOfSpace.rawValue)
            || (nsError.domain == NSPOSIXErrorDomain && nsError.code == Int(ENOSPC))
        if isOutOfSpace {
            let available = availableCapacity(payloadDirectory).flatMap { value in
                value >= 0 ? UInt64(value) : nil
            }
            return ShareDraftStoreError.insufficientStorage(
                requiredBytes: requiredBytes,
                availableBytes: available
            )
        }
        return error
    }

    private func clearPendingIfMatching() {
        let pendingURL = rootDirectory.appendingPathComponent(ShareDraftStore.pendingFileName)
        guard let data = try? Data(contentsOf: pendingURL),
              let pending = try? JSONDecoder().decode(
                ShareDraftStore.PendingDraft.self,
                from: data
              ),
              pending.id == id else { return }
        try? fileManager.removeItem(at: pendingURL)
    }
}

/// Resolves the race between a background provider callback and a user closing
/// the extension. A draft accepted before cancellation is returned for cleanup;
/// a draft produced afterward is rejected so its callback can discard it.
final class ShareDraftImportGate {
    private let lock = NSLock()
    private var isCancelled = false
    private var acceptedDraftID: UUID?

    func accept(_ id: UUID) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard !isCancelled else { return false }
        acceptedDraftID = id
        return true
    }

    func cancel() -> UUID? {
        lock.lock()
        defer { lock.unlock() }
        isCancelled = true
        defer { acceptedDraftID = nil }
        return acceptedDraftID
    }
}

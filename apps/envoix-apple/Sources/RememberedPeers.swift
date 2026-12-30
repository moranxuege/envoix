import Foundation
import LocalAuthentication
import Security

struct RememberedPeerSummary: Equatable, Identifiable, CustomDebugStringConvertible {
    let relationshipID: String
    var label: String
    var generation: UInt64
    var previousGeneration: UInt64?
    let broker: String
    let relay: String

    var id: String { relationshipID }

    var debugDescription: String {
        "RememberedPeerSummary(label: \(label), generation: \(generation))"
    }
}

struct RememberedPeerSessionMaterial: Equatable {
    let summary: RememberedPeerSummary
    let opaqueCredential: Data
}

private struct RememberedPeerRecord: Codable, Equatable {
    let relationshipID: String
    var label: String
    let credentialReference: String
    var generation: UInt64
    var previousGeneration: UInt64?
    let broker: String
    let relay: String

    var summary: RememberedPeerSummary {
        RememberedPeerSummary(
            relationshipID: relationshipID,
            label: label,
            generation: generation,
            previousGeneration: previousGeneration,
            broker: broker,
            relay: relay
        )
    }
}

struct PendingRememberedPeer {
    let relationshipID: String
    let label: String
    let credentialReference: String
    let broker: String
    let relay: String
}

enum RememberedPeerStoreError: LocalizedError, Equatable {
    case invalidLabel
    case missingCredential
    case activeTransfer
    case inactiveSession
    case credentialStorageUnavailable
    case credentialInteractionRequired
    case keychain(OSStatus)
    case corruptMetadata

    var errorDescription: String? {
        switch self {
        case .invalidLabel:
            return "Enter a device label."
        case .missingCredential:
            return "This remembered device is unavailable and must be paired again."
        case .activeTransfer:
            return "This remembered device is already in use."
        case .inactiveSession:
            return "This remembered-device session is no longer active."
        case .credentialStorageUnavailable:
            return "Local credential storage is unavailable."
        case .credentialInteractionRequired:
            return "Protected credentials are unavailable. Unlock this device and try again."
        case .keychain:
            return "Protected credential storage is unavailable."
        case .corruptMetadata:
            return "Remembered-device metadata is corrupt."
        }
    }
}

protocol RememberedPeerStoring: AnyObject, Sendable {
    func prepare(label: String, broker: String, relay: String) throws -> PendingRememberedPeer
    func discardPrepared(_ pending: PendingRememberedPeer) throws
    func peers() throws -> [RememberedPeerSummary]
    func credential(for peer: RememberedPeerSummary) throws -> Data
    func sessionMaterial(relationshipID: String) throws -> RememberedPeerSessionMaterial
    func acquireSession(_ relationshipID: String) throws
    func releaseSession(_ relationshipID: String)
    func create(
        _ pending: PendingRememberedPeer,
        opaqueCredential: Data,
        generation: UInt64
    ) throws
    func rotate(
        relationshipID: String,
        opaqueCredential: Data,
        generation: UInt64
    ) throws
    func advanceGeneration(relationshipID: String, generation: UInt64) throws
    func delete(_ peer: RememberedPeerSummary) throws
}

extension RememberedPeerStoring {
    func advanceGeneration(relationshipID: String, generation: UInt64) throws {
        let current = try sessionMaterial(relationshipID: relationshipID)
        try rotate(relationshipID: relationshipID, opaqueCredential: current.opaqueCredential, generation: generation)
    }
}

final class RememberedPeerStore: RememberedPeerStoring, @unchecked Sendable {
    static let shared = RememberedPeerStore()

    private let lock = NSLock()
    private let credentialStore: RememberedCredentialStoring
    private let metadataFileURL: URL?
    private var activeRelationships = Set<String>()

    init(
        credentialStore: RememberedCredentialStoring? = nil,
        metadataFileURL: URL? = nil
    ) {
        self.credentialStore = credentialStore ?? Self.makeDefaultCredentialStore()
        self.metadataFileURL = metadataFileURL
    }

    static func makeDefaultCredentialStore() -> RememberedCredentialStoring {
        AppleCredentialStore()
    }

    func prepare(label: String, broker: String, relay: String) throws -> PendingRememberedPeer {
        let label = label.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !label.isEmpty, label.count <= 64 else {
            throw RememberedPeerStoreError.invalidLabel
        }
        return PendingRememberedPeer(
            relationshipID: UUID().uuidString,
            label: label,
            credentialReference: UUID().uuidString,
            broker: broker,
            relay: relay
        )
    }

    func discardPrepared(_: PendingRememberedPeer) throws {}

    func peers() throws -> [RememberedPeerSummary] {
        try lock.withEnvoixLock {
            try readMetadata()
                .sorted { $0.label.localizedCaseInsensitiveCompare($1.label) == .orderedAscending }
                .map(\.summary)
        }
    }

    func credential(for peer: RememberedPeerSummary) throws -> Data {
        try sessionMaterial(relationshipID: peer.relationshipID).opaqueCredential
    }

    func sessionMaterial(relationshipID: String) throws -> RememberedPeerSessionMaterial {
        try lock.withEnvoixLock {
            guard let record = try readMetadata().first(where: {
                $0.relationshipID == relationshipID
            }) else {
                throw RememberedPeerStoreError.missingCredential
            }
            return RememberedPeerSessionMaterial(
                summary: record.summary,
                opaqueCredential: try credentialStore.get(record.credentialReference)
            )
        }
    }

    func acquireSession(_ relationshipID: String) throws {
        try lock.withEnvoixLock {
            guard activeRelationships.insert(relationshipID).inserted else {
                throw RememberedPeerStoreError.activeTransfer
            }
        }
    }

    func releaseSession(_ relationshipID: String) {
        _ = lock.withEnvoixLock {
            activeRelationships.remove(relationshipID)
        }
    }

    func create(
        _ pending: PendingRememberedPeer,
        opaqueCredential: Data,
        generation: UInt64
    ) throws {
        try lock.withEnvoixLock {
            guard activeRelationships.contains(pending.relationshipID) else {
                throw RememberedPeerStoreError.inactiveSession
            }
            var peers = try readMetadata()
            let record = RememberedPeerRecord(
                relationshipID: pending.relationshipID,
                label: pending.label,
                credentialReference: pending.credentialReference,
                generation: generation,
                previousGeneration: nil,
                broker: pending.broker,
                relay: pending.relay
            )
            if let existing = peers.first(where: {
                $0.relationshipID == record.relationshipID || $0.credentialReference == record.credentialReference
            }) {
                guard existing == record,
                      try credentialStore.get(record.credentialReference) == opaqueCredential else {
                    throw RememberedPeerStoreError.corruptMetadata
                }
                return
            }
            peers.append(record)
            try commit(peers, reference: record.credentialReference, from: nil, to: opaqueCredential)
        }
    }

    func advanceGeneration(relationshipID: String, generation: UInt64) throws {
        try updateGeneration(relationshipID: relationshipID, generation: generation, replacement: nil)
    }

    func rotate(
        relationshipID: String,
        opaqueCredential: Data,
        generation: UInt64
    ) throws {
        try updateGeneration(relationshipID: relationshipID, generation: generation, replacement: opaqueCredential)
    }

    private func updateGeneration(relationshipID: String, generation: UInt64, replacement: Data?) throws {
        try lock.withEnvoixLock {
            guard activeRelationships.contains(relationshipID) else {
                throw RememberedPeerStoreError.inactiveSession
            }
            var peers = try readMetadata()
            guard let index = peers.firstIndex(where: { $0.relationshipID == relationshipID }) else {
                throw RememberedPeerStoreError.missingCredential
            }
            let oldGeneration = peers[index].generation
            guard generation >= oldGeneration else {
                throw RememberedPeerStoreError.corruptMetadata
            }
            if generation == oldGeneration { return }
            let reference = peers[index].credentialReference
            let current = try credentialStore.get(reference)
            peers[index].previousGeneration = oldGeneration
            peers[index].generation = generation
            try commit(peers, reference: reference, from: current, to: replacement ?? current)
        }
    }

    func delete(_ peer: RememberedPeerSummary) throws {
        try lock.withEnvoixLock {
            guard !activeRelationships.contains(peer.relationshipID) else {
                throw RememberedPeerStoreError.activeTransfer
            }
            var peers = try readMetadata()
            guard let index = peers.firstIndex(where: {
                $0.relationshipID == peer.relationshipID
            }) else { return }
            let reference = peers.remove(at: index).credentialReference
            let previous: Data?
            do {
                previous = try credentialStore.get(reference)
            } catch RememberedPeerStoreError.missingCredential {
                previous = nil
            }
            try commit(peers, reference: reference, from: previous, to: nil)
        }
    }

    /// Keep the existing Keychain reference and access policy. Roll back
    /// changed bytes if the protected index cannot publish the new state.
    private func commit(_ peers: [RememberedPeerRecord], reference: String, from old: Data?, to new: Data?) throws {
        func replace(_ credential: Data?) throws {
            if let credential {
                try credentialStore.put(reference, credential)
            } else {
                try credentialStore.delete(reference)
            }
        }
        let changed = old != new
        if changed { try replace(new) }
        do {
            try writeMetadata(peers)
        } catch {
            if changed { try replace(old) }
            throw error
        }
    }

    func delete(relationshipID: String) {
        guard let peer = try? peers().first(where: { $0.relationshipID == relationshipID }) else {
            return
        }
        try? delete(peer)
    }

    private func readMetadata() throws -> [RememberedPeerRecord] {
        let url = try metadataURL()
        do {
            return try JSONDecoder().decode(
                [RememberedPeerRecord].self,
                from: Data(contentsOf: url)
            )
        } catch CocoaError.fileReadNoSuchFile {
            return []
        } catch is DecodingError {
            throw RememberedPeerStoreError.corruptMetadata
        } catch {
            throw RememberedPeerStoreError.credentialStorageUnavailable
        }
    }

    private func writeMetadata(_ peers: [RememberedPeerRecord]) throws {
        let data = try JSONEncoder().encode(peers)
        let url = try metadataURL()
        do {
            try data.write(to: url, options: [.atomic, .completeFileProtection])
        } catch {
            throw RememberedPeerStoreError.credentialStorageUnavailable
        }
    }

    private func metadataURL() throws -> URL {
        if let metadataFileURL {
            let directory = metadataFileURL.deletingLastPathComponent()
            try FileManager.default.createDirectory(
                at: directory,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
            return metadataFileURL
        }
        guard let support = FileManager.default.urls(
            for: .applicationSupportDirectory,
            in: .userDomainMask
        ).first else {
            throw RememberedPeerStoreError.corruptMetadata
        }
        let directory = support.appendingPathComponent("envoix/relationships", isDirectory: true)
        try FileManager.default.createDirectory(
            at: directory,
            withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700]
        )
        return directory.appendingPathComponent("remembered-peers-v1.json")
    }
}

final class RememberPersistenceContext: @unchecked Sendable {
    private enum Target {
        case pending(PendingRememberedPeer)
        case relationship(String, handle: String, release: @Sendable (String) -> Void)
    }

    private let lock = NSLock()
    private let store: RememberedPeerStoring
    private let target: Target
    private let relationshipLease: String?
    private var createdRelationshipID: String?

    init(
        pending: PendingRememberedPeer,
        store: RememberedPeerStoring = RememberedPeerStore.shared
    ) throws {
        try store.acquireSession(pending.relationshipID)
        self.store = store
        target = .pending(pending)
        relationshipLease = pending.relationshipID
    }

    init(
        peer: RememberedPeerSummary,
        store: RememberedPeerStoring,
        register: (Data) throws -> String,
        release: @escaping @Sendable (String) -> Void
    ) throws {
        try store.acquireSession(peer.relationshipID)
        do {
            let handle = try register(store.credential(for: peer))
            target = .relationship(peer.relationshipID, handle: handle, release: release)
        } catch {
            store.releaseSession(peer.relationshipID)
            throw error
        }
        self.store = store
        relationshipLease = peer.relationshipID
    }

    var credentialReference: String? {
        guard case let .relationship(_, handle, _) = target else { return nil }
        return handle
    }

    deinit {
        let pending = lock.withEnvoixLock { () -> PendingRememberedPeer? in
            guard createdRelationshipID == nil,
                  case let .pending(pending) = target else {
                return nil
            }
            return pending
        }
        if let pending {
            try? store.discardPrepared(pending)
        }
        if case let .relationship(_, handle, release) = target {
            release(handle)
        }
        if let relationshipLease {
            store.releaseSession(relationshipLease)
        }
    }

    func persist(_ opaqueCredential: Data, generation: UInt64) -> Bool {
        lock.withEnvoixLock {
            do {
                if let createdRelationshipID {
                    try store.rotate(
                        relationshipID: createdRelationshipID,
                        opaqueCredential: opaqueCredential,
                        generation: generation
                    )
                } else {
                    switch target {
                    case let .pending(pending):
                        try store.create(
                            pending,
                            opaqueCredential: opaqueCredential,
                            generation: generation
                        )
                        createdRelationshipID = pending.relationshipID
                    case let .relationship(relationshipID, _, _):
                        try store.rotate(
                            relationshipID: relationshipID,
                            opaqueCredential: opaqueCredential,
                            generation: generation
                        )
                    }
                }
                return true
            } catch {
                return false
            }
        }
    }
}

protocol RememberedCredentialStoring {
    func put(_ reference: String, _ credential: Data) throws
    func get(_ reference: String) throws -> Data
    func delete(_ reference: String) throws
}

#if os(macOS) && DEBUG
/// Development and test-only credential storage. Production code must use the
/// non-interactive Keychain store and may not fall back here.
final class MacOSFileCredentialStore: RememberedCredentialStoring {
    private static let directoryPermissions = 0o700
    private static let credentialPermissions = 0o600

    private let directoryURL: URL

    init(directoryURL: URL) {
        self.directoryURL = directoryURL
    }

    func put(_ reference: String, _ credential: Data) throws {
        let url = try credentialURL(reference)
        do {
            try credential.write(to: url, options: [.atomic, .completeFileProtection])
            try FileManager.default.setAttributes(
                [.posixPermissions: Self.credentialPermissions],
                ofItemAtPath: url.path
            )
        } catch {
            throw RememberedPeerStoreError.credentialStorageUnavailable
        }
    }

    func get(_ reference: String) throws -> Data {
        let url = try credentialURL(reference)
        guard FileManager.default.fileExists(atPath: url.path) else {
            throw RememberedPeerStoreError.missingCredential
        }
        do {
            return try Data(contentsOf: url)
        } catch {
            throw RememberedPeerStoreError.credentialStorageUnavailable
        }
    }

    func delete(_ reference: String) throws {
        let url = try credentialURL(reference)
        guard FileManager.default.fileExists(atPath: url.path) else { return }
        do {
            try FileManager.default.removeItem(at: url)
        } catch {
            throw RememberedPeerStoreError.credentialStorageUnavailable
        }
    }

    private func credentialURL(_ reference: String) throws -> URL {
        guard UUID(uuidString: reference) != nil else {
            throw RememberedPeerStoreError.corruptMetadata
        }
        try prepareDirectory()
        return directoryURL.appendingPathComponent(reference, isDirectory: false)
    }

    private func prepareDirectory() throws {
        do {
            try FileManager.default.createDirectory(
                at: directoryURL,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: Self.directoryPermissions]
            )
            try FileManager.default.setAttributes(
                [.posixPermissions: Self.directoryPermissions],
                ofItemAtPath: directoryURL.path
            )
        } catch {
            throw RememberedPeerStoreError.credentialStorageUnavailable
        }
    }
}
#endif

final class AppleCredentialStore: RememberedCredentialStoring {
    private static let service = "com.envoix.remembered-credential.v1"

    private let keychain: AppleKeychainAccessing

    init(keychain: AppleKeychainAccessing? = nil) {
        self.keychain = keychain ?? SystemAppleKeychainAccess()
    }

    func put(_ reference: String, _ credential: Data) throws {
        let query = baseQuery(reference)
        let update: [CFString: Any] = [
            kSecValueData: credential,
            kSecAttrAccessible: kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
        ]
        let updateStatus = keychain.update(query, attributes: update)
        if updateStatus == errSecSuccess { return }
        guard updateStatus == errSecItemNotFound else {
            throw credentialError(for: updateStatus)
        }
        var item = query
        update.forEach { item[$0] = $1 }
        let addStatus = keychain.add(item)
        guard addStatus == errSecSuccess else {
            throw credentialError(for: addStatus)
        }
    }

    func get(_ reference: String) throws -> Data {
        var query = baseQuery(reference)
        query[kSecReturnData] = true
        query[kSecMatchLimit] = kSecMatchLimitOne
        let (status, data) = keychain.copyMatching(query)
        if status == errSecItemNotFound {
            throw RememberedPeerStoreError.missingCredential
        }
        guard status == errSecSuccess, let data else {
            throw credentialError(for: status)
        }
        return data
    }

    func delete(_ reference: String) throws {
        let status = keychain.delete(baseQuery(reference))
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw credentialError(for: status)
        }
    }

    private func baseQuery(_ reference: String) -> [CFString: Any] {
        let authenticationContext = LAContext()
        authenticationContext.interactionNotAllowed = true
        return [
            kSecClass: kSecClassGenericPassword,
            kSecAttrService: Self.service,
            kSecAttrAccount: reference,
            kSecAttrSynchronizable: false,
            kSecUseAuthenticationContext: authenticationContext,
            kSecUseDataProtectionKeychain: true,
        ]
    }

    private func credentialError(for status: OSStatus) -> RememberedPeerStoreError {
        switch status {
        case errSecInteractionNotAllowed,
             errSecInteractionRequired,
             errSecAuthFailed,
             errSecUserCanceled:
            return .credentialInteractionRequired
        default:
            return .keychain(status)
        }
    }
}

extension NSLock {
    func withEnvoixLock<T>(_ body: () throws -> T) rethrows -> T {
        lock()
        defer { unlock() }
        return try body()
    }
}

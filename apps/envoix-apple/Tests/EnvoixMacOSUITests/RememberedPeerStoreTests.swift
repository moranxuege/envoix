import Foundation
import LocalAuthentication
import Security
import XCTest

final class RememberedPeerStoreTests: XCTestCase {
    /// Use a separate file in the same directory. Only a protected write
    /// denial changes the expected behavior of the store under test.
    private func canWriteProtectedFile(in directory: URL) throws -> Bool {
        try FileManager.default.createDirectory(
            at: directory,
            withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700]
        )
        let control = directory.appendingPathComponent("protection-control")
        defer { try? FileManager.default.removeItem(at: control) }
        let bytes = Data([0])
        try bytes.write(to: control, options: .atomic)
        XCTAssertEqual(try Data(contentsOf: control), bytes)
        do {
            try bytes.write(to: control, options: [.atomic, .completeFileProtection])
            return true
        } catch CocoaError.fileWriteNoPermission {
            return false
        }
    }

    private func withStoredPeer(
        _ test: (RememberedPeerStore, RecordingCredentialStore, PendingRememberedPeer, URL) throws -> Void
    ) throws {
        let credentials = RecordingCredentialStore()
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let index = directory.appendingPathComponent("remembered.json")
        let store = RememberedPeerStore(credentialStore: credentials, metadataFileURL: index)
        let peer = try store.prepare(label: "WSL Agent", broker: "udp://broker.example:8555", relay: "")
        let secret = Data([1, 2, 3, 4])
        try store.acquireSession(peer.relationshipID)
        if try canWriteProtectedFile(in: directory) {
            try store.create(peer, opaqueCredential: secret, generation: 0)
        } else {
            XCTAssertThrowsError(try store.create(peer, opaqueCredential: secret, generation: 0))
            XCTAssertFalse(FileManager.default.fileExists(atPath: index.path))
            XCTAssertEqual(credentials.putCallCount, 1)
            XCTAssertEqual(credentials.deleteCallCount, 1)
            XCTAssertTrue(credentials.isEmpty)
            // Exercise listing and rollback even while the host is locked.
            // The fixture contains only synthetic metadata, never credentials.
            let record: [String: Any] = [
                "relationshipID": peer.relationshipID, "label": peer.label,
                "credentialReference": peer.credentialReference, "generation": 0,
                "broker": peer.broker, "relay": peer.relay,
            ]
            try JSONSerialization.data(withJSONObject: [record]).write(to: index)
            try credentials.put(peer.credentialReference, secret)
        }
        store.releaseSession(peer.relationshipID)
        try test(store, credentials, peer, index)
    }

    func testListingPeersDoesNotReadProtectedCredentials() throws {
        try withStoredPeer { store, credentials, _, _ in
            XCTAssertEqual(try store.peers().map(\.label), ["WSL Agent"])
            XCTAssertEqual(credentials.getCallCount, 0)
        }
    }

    func testAdvancingGenerationKeepsUnchangedKeychainBytesUntouched() throws {
        try withStoredPeer { store, credentials, peer, index in
            let writes = credentials.putCallCount
            let deletes = credentials.deleteCallCount
            try store.acquireSession(peer.relationshipID)
            defer { store.releaseSession(peer.relationshipID) }
            func advance() throws {
                try store.rotate(
                    relationshipID: peer.relationshipID,
                    opaqueCredential: Data([1, 2, 3, 4]),
                    generation: 1
                )
            }
            if try canWriteProtectedFile(in: index.deletingLastPathComponent()) {
                try advance()
                let updated = try XCTUnwrap(store.peers().first)
                XCTAssertEqual(updated.generation, 1)
                XCTAssertEqual(updated.previousGeneration, 0)
            } else {
                XCTAssertThrowsError(try advance())
                XCTAssertEqual(try store.peers().first?.generation, 0)
            }
            XCTAssertEqual(credentials.putCallCount, writes)
            XCTAssertEqual(credentials.deleteCallCount, deletes)
        }
    }

    func testAuthenticatedRefreshDoesNotRewriteOrCacheTheCredential() throws {
        try withStoredPeer { store, credentials, peer, index in
            let writes = credentials.putCallCount
            let reads = credentials.getCallCount
            try store.acquireSession(peer.relationshipID)
            defer { store.releaseSession(peer.relationshipID) }
            if try canWriteProtectedFile(in: index.deletingLastPathComponent()) {
                try store.advanceGeneration(relationshipID: peer.relationshipID, generation: 1)
                XCTAssertEqual(try store.peers().first?.generation, 1)
            } else {
                XCTAssertThrowsError(try store.advanceGeneration(relationshipID: peer.relationshipID, generation: 1)) { error in
                    XCTAssertEqual(error as? RememberedPeerStoreError, .credentialStorageUnavailable)
                }
            }
            XCTAssertEqual(credentials.getCallCount, reads + 1)
            XCTAssertEqual(credentials.putCallCount, writes)
        }
    }

    func testFailedMetadataCommitRestoresPreviousCredentialOnRotationAndRemoval() throws {
        for removing in [false, true] {
            try withStoredPeer { store, credentials, peer, index in
                let original = try store.sessionMaterial(relationshipID: peer.relationshipID)
                let backup = index.appendingPathExtension("saved")
                let files = FileManager.default
                // Fail publication after the vault mutation, regardless of
                // whether macOS currently permits protected writes.
                credentials.afterMutation = {
                    try files.moveItem(at: index, to: backup)
                    try files.createDirectory(at: index, withIntermediateDirectories: false)
                }
                if removing {
                    XCTAssertThrowsError(try store.delete(original.summary))
                } else {
                    try store.acquireSession(peer.relationshipID)
                    defer { store.releaseSession(peer.relationshipID) }
                    XCTAssertThrowsError(try store.rotate(
                        relationshipID: peer.relationshipID,
                        opaqueCredential: Data([9]),
                        generation: 1
                    ))
                }
                XCTAssertTrue(files.fileExists(atPath: backup.path))
                try files.removeItem(at: index)
                try files.moveItem(at: backup, to: index)
                XCTAssertEqual(try store.sessionMaterial(relationshipID: peer.relationshipID), original)
            }
        }
    }

    func testConflictingCreationCannotReplaceAnExistingPairing() throws {
        try withStoredPeer { store, credentials, peer, _ in
            let original = try store.sessionMaterial(relationshipID: peer.relationshipID)
            let writes = credentials.putCallCount
            try store.acquireSession(peer.relationshipID)
            defer { store.releaseSession(peer.relationshipID) }
            try store.create(peer, opaqueCredential: original.opaqueCredential, generation: original.summary.generation)
            XCTAssertThrowsError(try store.create(peer, opaqueCredential: Data([9]), generation: 1))
            XCTAssertEqual(credentials.putCallCount, writes)
            XCTAssertEqual(try store.sessionMaterial(relationshipID: peer.relationshipID), original)
        }
    }

    func testUnavailablePeerIndexDoesNotTouchCredentials() throws {
        let files = FileManager.default
        let root = files.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? files.removeItem(at: root) }
        let index = root.appendingPathComponent("remembered.json")
        try files.createDirectory(at: index, withIntermediateDirectories: true)
        let credentials = RecordingCredentialStore()
        let store = RememberedPeerStore(credentialStore: credentials, metadataFileURL: index)
        let pending = try store.prepare(label: "Test", broker: "", relay: "")
        try store.acquireSession(pending.relationshipID)
        defer { store.releaseSession(pending.relationshipID) }
        XCTAssertThrowsError(try store.create(pending, opaqueCredential: Data([1]), generation: 0)) { error in
            XCTAssertEqual(error as? RememberedPeerStoreError, .credentialStorageUnavailable)
        }
        XCTAssertEqual(credentials.putCallCount, 0)
        XCTAssertEqual(credentials.getCallCount, 0)
        XCTAssertEqual(credentials.deleteCallCount, 0)

        try files.removeItem(at: index)
        try Data("corrupt".utf8).write(to: index)
        XCTAssertThrowsError(try store.peers()) { error in
            XCTAssertEqual(error as? RememberedPeerStoreError, .corruptMetadata)
        }
    }

    func testMacOSUsesKeychainCredentialStoreByDefault() {
        XCTAssertTrue(
            RememberedPeerStore.makeDefaultCredentialStore() is AppleCredentialStore
        )
    }

    #if DEBUG
    func testFileCredentialStoreRoundTripsWithRestrictedPermissions() throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = MacOSFileCredentialStore(directoryURL: directory)
        let reference = UUID().uuidString
        let credential = Data([1, 2, 3, 4])

        guard try canWriteProtectedFile(in: directory) else {
            XCTAssertThrowsError(try store.put(reference, credential)) { error in
                XCTAssertEqual(error as? RememberedPeerStoreError, .credentialStorageUnavailable)
            }
            XCTAssertFalse(FileManager.default.fileExists(atPath: directory.appendingPathComponent(reference).path))
            return
        }
        try store.put(reference, credential)

        let reopenedStore = MacOSFileCredentialStore(directoryURL: directory)
        XCTAssertEqual(try reopenedStore.get(reference), credential)
        let directoryPermissions = try XCTUnwrap(
            FileManager.default.attributesOfItem(atPath: directory.path)[.posixPermissions]
                as? NSNumber
        )
        let credentialPermissions = try XCTUnwrap(
            FileManager.default.attributesOfItem(
                atPath: directory.appendingPathComponent(reference).path
            )[.posixPermissions] as? NSNumber
        )
        XCTAssertEqual(directoryPermissions.intValue & 0o777, 0o700)
        XCTAssertEqual(credentialPermissions.intValue & 0o777, 0o600)

        try reopenedStore.delete(reference)
        XCTAssertThrowsError(try reopenedStore.get(reference)) { error in
            guard case RememberedPeerStoreError.missingCredential = error else {
                return XCTFail("Unexpected error: \(error)")
            }
        }
    }

    func testFileCredentialStoreRejectsPathTraversal() throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = MacOSFileCredentialStore(directoryURL: directory)

        XCTAssertThrowsError(try store.put("../credential", Data([1]))) { error in
            guard case RememberedPeerStoreError.corruptMetadata = error else {
                return XCTFail("Unexpected error: \(error)")
            }
        }
    }
    #endif

    func testKeychainCredentialStoreAlwaysDisablesAuthenticationUI() throws {
        let keychain = RecordingAppleKeychainAccess()
        let store = AppleCredentialStore(keychain: keychain)
        let credential = Data([1, 2, 3, 4])

        try store.put(UUID().uuidString, credential)
        XCTAssertEqual(try store.get(UUID().uuidString), credential)
        try store.delete(UUID().uuidString)

        XCTAssertEqual(keychain.queries.count, 3)
        for query in keychain.queries {
            let context = try XCTUnwrap(query[kSecUseAuthenticationContext] as? LAContext)
            XCTAssertTrue(context.interactionNotAllowed)
            XCTAssertEqual(query[kSecUseDataProtectionKeychain] as? Bool, true)
        }
    }

    func testKeychainInteractionFailuresFailClosedWithoutAddFallback() {
        let statuses = [
            errSecInteractionNotAllowed,
            errSecInteractionRequired,
            errSecAuthFailed,
            errSecUserCanceled,
        ]

        for status in statuses {
            let keychain = RecordingAppleKeychainAccess()
            keychain.updateStatus = status
            let store = AppleCredentialStore(keychain: keychain)

            assertCredentialInteractionRequired {
                try store.put(UUID().uuidString, Data([1]))
            }
            XCTAssertEqual(keychain.updateCallCount, 1)
            XCTAssertEqual(keychain.addCallCount, 0)
        }
    }

    func testKeychainAddInteractionFailureDoesNotRetry() {
        let keychain = RecordingAppleKeychainAccess()
        keychain.updateStatus = errSecItemNotFound
        keychain.addStatus = errSecInteractionNotAllowed
        let store = AppleCredentialStore(keychain: keychain)

        assertCredentialInteractionRequired {
            try store.put(UUID().uuidString, Data([1]))
        }
        XCTAssertEqual(keychain.updateCallCount, 1)
        XCTAssertEqual(keychain.addCallCount, 1)
    }

    func testKeychainReadAndDeleteInteractionFailuresFailClosed() {
        let keychain = RecordingAppleKeychainAccess()
        keychain.copyStatus = errSecAuthFailed
        keychain.deleteStatus = errSecInteractionRequired
        let store = AppleCredentialStore(keychain: keychain)

        assertCredentialInteractionRequired {
            _ = try store.get(UUID().uuidString)
        }
        assertCredentialInteractionRequired {
            try store.delete(UUID().uuidString)
        }
        XCTAssertEqual(keychain.copyCallCount, 1)
        XCTAssertEqual(keychain.deleteCallCount, 1)
    }

    private func assertCredentialInteractionRequired(
        _ operation: () throws -> Void,
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        XCTAssertThrowsError(try operation(), file: file, line: line) { error in
            guard case RememberedPeerStoreError.credentialInteractionRequired = error else {
                return XCTFail("Unexpected error: \(error)", file: file, line: line)
            }
        }
    }
}

private final class RecordingCredentialStore: RememberedCredentialStoring {
    private var values: [String: Data] = [:]
    var isEmpty: Bool { values.isEmpty }
    var afterMutation: (() throws -> Void)?
    private(set) var getCallCount = 0
    private(set) var putCallCount = 0
    private(set) var deleteCallCount = 0

    private func didChange() throws {
        let action = afterMutation
        afterMutation = nil
        try action?()
    }

    func put(_ reference: String, _ credential: Data) throws {
        putCallCount += 1
        values[reference] = credential
        try didChange()
    }

    func get(_ reference: String) throws -> Data {
        getCallCount += 1
        guard let value = values[reference] else {
            throw RememberedPeerStoreError.missingCredential
        }
        return value
    }

    func delete(_ reference: String) throws {
        deleteCallCount += 1
        values.removeValue(forKey: reference)
        try didChange()
    }
}

private final class RecordingAppleKeychainAccess: AppleKeychainAccessing {
    var updateStatus = errSecSuccess
    var addStatus = errSecSuccess
    var copyStatus = errSecSuccess
    var copyData = Data([1, 2, 3, 4])
    var deleteStatus = errSecSuccess

    private(set) var queries: [[CFString: Any]] = []
    private(set) var updateCallCount = 0
    private(set) var addCallCount = 0
    private(set) var copyCallCount = 0
    private(set) var deleteCallCount = 0

    func update(
        _ query: [CFString: Any],
        attributes _: [CFString: Any]
    ) -> OSStatus {
        queries.append(query)
        updateCallCount += 1
        return updateStatus
    }

    func add(_ item: [CFString: Any]) -> OSStatus {
        queries.append(item)
        addCallCount += 1
        return addStatus
    }

    func copyMatching(_ query: [CFString: Any]) -> (OSStatus, Data?) {
        queries.append(query)
        copyCallCount += 1
        return (copyStatus, copyData)
    }

    func delete(_ query: [CFString: Any]) -> OSStatus {
        queries.append(query)
        deleteCallCount += 1
        return deleteStatus
    }
}

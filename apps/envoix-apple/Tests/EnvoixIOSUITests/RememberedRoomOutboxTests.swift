import Combine
import XCTest
@testable import Envoix_iOS

final class RememberedRoomOutboxTests: XCTestCase {
    func testDeliveredCleanupWaitsForNativeSendOwnershipRelease() {
        XCTAssertFalse(RememberedRoomOutboxDeliveryCleanupPolicy.canFinalize(
            state: .delivered,
            activityMatches: true,
            senderOwnsNativeOperation: true
        ))
        XCTAssertTrue(RememberedRoomOutboxDeliveryCleanupPolicy.canFinalize(
            state: .delivered,
            activityMatches: true,
            senderOwnsNativeOperation: false
        ))
        XCTAssertFalse(RememberedRoomOutboxDeliveryCleanupPolicy.canFinalize(
            state: .finalizingDelivery,
            activityMatches: true,
            senderOwnsNativeOperation: false
        ))
        XCTAssertFalse(RememberedRoomOutboxDeliveryCleanupPolicy.canFinalize(
            state: .delivered,
            activityMatches: false,
            senderOwnsNativeOperation: false
        ))
    }

    func testFailureAttentionWaitsForNativeSendOwnershipRelease() {
        XCTAssertFalse(RememberedRoomOutboxDeliveryCleanupPolicy.canPublishNeedsAttention(
            state: .failed,
            activityMatches: true,
            senderOwnsNativeOperation: true
        ))
        XCTAssertFalse(RememberedRoomOutboxDeliveryCleanupPolicy.canPublishNeedsAttention(
            state: .canceled,
            activityMatches: true,
            senderOwnsNativeOperation: true
        ))
        XCTAssertTrue(RememberedRoomOutboxDeliveryCleanupPolicy.canPublishNeedsAttention(
            state: .failed,
            activityMatches: true,
            senderOwnsNativeOperation: false
        ))
        XCTAssertFalse(RememberedRoomOutboxDeliveryCleanupPolicy.canPublishNeedsAttention(
            state: .delivered,
            activityMatches: true,
            senderOwnsNativeOperation: false
        ))
        XCTAssertFalse(RememberedRoomOutboxDeliveryCleanupPolicy.canPublishNeedsAttention(
            state: .failed,
            activityMatches: false,
            senderOwnsNativeOperation: false
        ))
    }

    func testClaimPersistsAndInterruptedOfferRequiresExplicitRetry() throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        var now: Int64 = 1_000
        let file = root.appendingPathComponent("outbox.json")
        let store = RememberedRoomOutboxStore(
            fileURL: file,
            clockEpochMilliseconds: { now }
        )
        let queued = try store.enqueue(
            relationshipID: "relationship-a",
            jobID: "0123456789abcdef0123456789abcdef",
            rootNames: ["Photos"],
            itemCount: 2,
            directoryCount: 0,
            totalBytes: 4_096
        )

        now = 2_000
        let claimed = try XCTUnwrap(store.claimNext(relationshipID: "relationship-a"))
        XCTAssertEqual(claimed.id, queued.id)
        XCTAssertEqual(claimed.state, .offering)
        XCTAssertNil(try store.claimNext(relationshipID: "relationship-a"))

        let restored = RememberedRoomOutboxStore(
            fileURL: file,
            clockEpochMilliseconds: { 3_000 }
        )
        XCTAssertEqual(try restored.reconcileInterruptedAttempts(), 1)
        let interrupted = try XCTUnwrap(restored.entries().first)
        XCTAssertEqual(interrupted.state, .needsAttention)
        XCTAssertTrue(interrupted.lastError?.contains("interrupted") == true)
        XCTAssertTrue(try restored.retry(id: interrupted.id))
        XCTAssertEqual(try restored.entries().first?.state, .queued)
    }

    func testOfferIdentityRejectsStaleCompletion() throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let store = RememberedRoomOutboxStore(
            fileURL: root.appendingPathComponent("outbox.json"),
            clockEpochMilliseconds: { 1_000 }
        )
        let queued = try store.enqueue(
            relationshipID: "relationship-a",
            jobID: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            rootNames: ["one"],
            itemCount: 1,
            directoryCount: 0,
            totalBytes: 1
        )
        let first = try XCTUnwrap(store.claimNext(relationshipID: "relationship-a"))

        XCTAssertFalse(try store.requeue(id: queued.id, offerID: "stale"))
        XCTAssertTrue(
            try store.requeue(
                id: queued.id,
                offerID: try XCTUnwrap(first.offerID)
            )
        )
        let second = try XCTUnwrap(store.claimNext(relationshipID: "relationship-a"))
        XCTAssertFalse(
            try store.markTransferring(
                id: queued.id,
                offerID: try XCTUnwrap(first.offerID),
                activityID: "old"
            )
        )
        XCTAssertTrue(
            try store.markTransferring(
                id: queued.id,
                offerID: try XCTUnwrap(second.offerID),
                activityID: "new"
            )
        )
        XCTAssertEqual(try store.entries().first?.activityID, "new")
    }

    func testSameManifestJobIsDeduplicatedWithinRoom() throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let store = RememberedRoomOutboxStore(
            fileURL: root.appendingPathComponent("outbox.json"),
            clockEpochMilliseconds: { 1_000 }
        )
        let first = try store.enqueue(
            relationshipID: "relationship-a",
            jobID: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            rootNames: ["first"],
            itemCount: 1,
            directoryCount: 0,
            totalBytes: 2
        )
        let duplicate = try store.enqueue(
            relationshipID: "relationship-a",
            jobID: first.jobID,
            rootNames: ["different projection"],
            itemCount: 9,
            directoryCount: 3,
            totalBytes: 99
        )

        XCTAssertEqual(first, duplicate)
        XCTAssertEqual(try store.entries().count, 1)
    }

    @MainActor
    private func prepare(
        _ urls: [URL],
        using sender: TransferViewModel,
        access: ShareDraftLease? = nil
    ) async throws {
        sender.prepareManifestSelection(selectedPaths: urls.map(\.path), sourceAccess: access)
        let deadline = Date().addingTimeInterval(10)
        while sender.isPreparingManifest, Date() < deadline {
            try await Task.sleep(for: .milliseconds(20))
        }
        XCTAssertTrue(sender.isManifestSelectionReady)
    }

    @MainActor
    private func queue(
        _ urls: [URL],
        using sender: TransferViewModel,
        in outbox: RememberedRoomOutboxStore,
        access: ShareDraftLease? = nil
    ) async throws -> RememberedRoomOutboxEntry {
        try await prepare(urls, using: sender, access: access)
        return try await sender.queuePreparedManifestForRememberedRoom(
            relationshipID: "room", outbox: outbox
        )
    }

    @MainActor
    private func start(
        _ entry: RememberedRoomOutboxEntry,
        using sender: TransferViewModel,
        in store: RememberedRoomOutboxStore,
        onRelease: @escaping @MainActor (String) -> Void
    ) async throws -> String {
        let settings = try RuntimeSettingsProvider.make(
            concurrentTransfers: false, language: "en",
            serverURL: "127.0.0.1:1", relayURL: "", speedLimit: 0
        )
        return try await sender.startQueuedRoomManifest(
            entry, roomCode: "fixture", settings: settings, outbox: store, onRelease: onRelease
        )
    }

    @MainActor
    func testQueuedSendSetupFailureDoesNotLeaveAPreparingActivity() async throws {
        let root = temporaryDirectory()
        let files = FileManager.default
        defer { try? files.removeItem(at: root) }
        let original = root.appendingPathComponent("original.txt")
        try Data("payload".utf8).write(to: original)
        let sender = TransferViewModel(applicationSupportDirectory: root)
        let store = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("outbox.json"))
        let entry = try await queue([original], using: sender, in: store)
        let offer = try XCTUnwrap(store.claimNext(relationshipID: "room"))
        let session = TransferCacheStore.manifestRoot(in: root)
            .appendingPathComponent("sessions")
            .appendingPathComponent(entry.jobID)
        try files.removeItem(at: session)
        try Data("occupied".utf8).write(to: session)
        do {
            _ = try await start(offer, using: sender, in: store) { _ in XCTFail("No native send expected") }
            _ = sender.cancel()
            XCTFail("A non-directory session path must stop the send")
        } catch {
            XCTAssertFalse(sender.isBusy)
            XCTAssertNil(sender.transferActivity)
        }
        XCTAssertEqual(try Data(contentsOf: session), Data("occupied".utf8))
        XCTAssertEqual(try store.entries(), [offer])
    }

    @MainActor
    func testOnlyTheCurrentOfferCanStartAndCancellationReportsAfterReleaseWithoutAView() async throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let original = root.appendingPathComponent("original.txt")
        try Data("payload".utf8).write(to: original)
        let sender = TransferViewModel(applicationSupportDirectory: root)
        let store = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("outbox.json"))
        _ = try await queue([original], using: sender, in: store)
        let stale = try XCTUnwrap(store.claimNext(relationshipID: "room"))
        XCTAssertTrue(try store.requeue(id: stale.id, offerID: XCTUnwrap(stale.offerID)))
        let current = try XCTUnwrap(store.claimNext(relationshipID: "room"))
        do {
            _ = try await start(stale, using: sender, in: store) { _ in XCTFail("Stale offer started") }
            _ = sender.cancel()
            XCTFail("A previous offer cannot start this attempt")
        } catch {
            XCTAssertNil(sender.transferActivity)
            XCTAssertEqual(try store.entries(), [current])
        }

        var results: [String] = []
        let id = try await start(current, using: sender, in: store) { activityID in
            XCTAssertFalse(sender.ownsNativeSendOperation(activityID: activityID))
            XCTAssertEqual(sender.presentationState, .canceled)
            results.append(activityID)
        }
        XCTAssertEqual(try store.entries().first?.activityID, id)
        XCTAssertTrue(sender.cancel())
        XCTAssertTrue(results.isEmpty)
        for _ in 0..<100 where results.isEmpty {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertEqual(results, [id])
        XCTAssertFalse(sender.isBusy)
        XCTAssertEqual(try Data(contentsOf: original), Data("payload".utf8))
    }

    @MainActor
    func testReplacingAndCancelingDraftsReleaseOnlyUnqueuedJobsWithoutRelaunch() async throws {
        let root = temporaryDirectory()
        let files = FileManager.default
        defer { try? files.removeItem(at: root) }
        let outbox = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("index.json"))
        let first = root.appendingPathComponent("first.txt")
        let second = root.appendingPathComponent("second.txt")
        try Data([1]).write(to: first)
        try Data([2]).write(to: second)
        let sender = TransferViewModel(applicationSupportDirectory: root)
        try await prepare([first], using: sender)
        let replaced = try XCTUnwrap(sender.preparedManifestJobID)
        let queued = try await queue([second], using: sender, in: outbox)
        XCTAssertFalse(sender.cancelManifestPreparation())
        try await prepare([first], using: sender)
        let canceled = try XCTUnwrap(sender.preparedManifestJobID)
        XCTAssertTrue(sender.cancelManifestPreparation())

        let manifest = TransferCacheStore.manifestRoot(in: root)
        func artifacts(_ id: String) -> [URL] {
            [manifest.appendingPathComponent("jobs/job-\(id).json"),
             manifest.appendingPathComponent("sessions/\(id)")]
        }
        let removed = artifacts(replaced) + artifacts(canceled)
        let deadline = Date().addingTimeInterval(5)
        while removed.contains(where: { files.fileExists(atPath: $0.path) }), Date() < deadline {
            try await Task.sleep(for: .milliseconds(20))
        }
        for url in removed { XCTAssertFalse(files.fileExists(atPath: url.path), url.lastPathComponent) }
        for url in artifacts(queued.jobID) { XCTAssertTrue(files.fileExists(atPath: url.path)) }
        XCTAssertEqual(try outbox.entries().map(\.jobID), [queued.jobID])
        XCTAssertEqual(try Data(contentsOf: first), Data([1]))
        XCTAssertEqual(try Data(contentsOf: second), Data([2]))
    }

    @MainActor
    func testQueuedFileUsesAnIndependentCopyUntilExpiry() async throws {
        let root = temporaryDirectory()
        let files = FileManager.default
        defer { try? files.removeItem(at: root) }
        var now: Int64 = 10_000
        let index = root.appendingPathComponent("outbox.json")
        let outbox = RememberedRoomOutboxStore(fileURL: index, clockEpochMilliseconds: { now })
        let original = root.appendingPathComponent("fixture.txt")
        let payload = Data("original bytes".utf8)
        try payload.write(to: original)
        let sender = TransferViewModel(applicationSupportDirectory: root)
        let entry = try await queue([original], using: sender, in: outbox)
        XCTAssertFalse(entry.requiresOriginalFiles)
        XCTAssertTrue(entry.sourcePaths.isEmpty)
        XCTAssertTrue(entry.sourceBookmarks.isEmpty)
        XCTAssertEqual(entry.rootNames, ["fixture.txt"])
        XCTAssertNil(sender.preparedManifestJobID)
        let jobs = TransferCacheStore.manifestRoot(in: root).appendingPathComponent("jobs")
        let cache = jobs.appendingPathComponent("job-\(entry.jobID).cache")
        let copies = try files.contentsOfDirectory(at: cache, includingPropertiesForKeys: nil)
        XCTAssertEqual(copies.count, 1)
        let changed = Data("new file, same path".utf8)
        try changed.write(to: original, options: .atomic)
        XCTAssertEqual(try Data(contentsOf: XCTUnwrap(copies.first)), payload)

        let restored = RememberedRoomOutboxStore(fileURL: index, clockEpochMilliseconds: { now })
        let cacheStore = try TransferCacheStore(applicationSupportDirectory: root, includeSharedDrafts: false)
        let owners = try TransferCacheOwners(outbox: restored)
        try cacheStore.cleanUnprotected(protecting: owners, createdBefore: .distantFuture)
        XCTAssertEqual(try cacheStore.summary(protecting: owners).protectedBytes, UInt64(payload.count))
        now = try XCTUnwrap(entry.expiryEpochMilliseconds)
        let expired = try XCTUnwrap(restored.refreshForExpiry().expired.first)
        try await sender.discardExpiredRoomManifestArtifacts([expired], store: restored)
        XCTAssertFalse(files.fileExists(atPath: cache.path))
        XCTAssertEqual(try Data(contentsOf: original), changed)
    }

    @MainActor
    func testTaskOverLimitRetainsEveryBookmarkAndCopiesNothing() async throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let outbox = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("outbox.json"))
        let half: UInt64 = 50 * 1024 * 1024
        let originals = try [half, half + 1].map { size in
            let url = root.appendingPathComponent("\(size).bin")
            try Data().write(to: url)
            let handle = try FileHandle(forWritingTo: url)
            defer { try? handle.close() }
            try handle.truncate(atOffset: size)
            return url
        }
        let sender = TransferViewModel(applicationSupportDirectory: root)
        let entry = try await queue(originals, using: sender, in: outbox)
        XCTAssertTrue(entry.requiresOriginalFiles)
        XCTAssertEqual(entry.sourcePaths.count, originals.count)
        XCTAssertEqual(entry.sourceBookmarks.count, originals.count)
        XCTAssertEqual(entry.totalBytes, half * 2 + 1)
        let cacheStore = try TransferCacheStore(applicationSupportDirectory: root, includeSharedDrafts: false)
        XCTAssertEqual(try cacheStore.summary(protecting: TransferCacheOwners(outbox: outbox)).totalBytes, 0)
        _ = try outbox.remove(id: entry.id)
        try await sender.discardQueuedRoomManifestArtifacts([entry], store: outbox)
        XCTAssertTrue(originals.allSatisfy { FileManager.default.fileExists(atPath: $0.path) })
    }

    @MainActor
    func testQueuedPhotoReusesItsClaimedDraftWithoutAnotherSnapshot() async throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let outbox = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("outbox.json"))
        let drafts = ShareDraftStore(rootDirectory: root.appendingPathComponent("drafts"))
        let photo = try drafts.stage(
            data: Data([1]), contentTypeIdentifier: "public.jpeg", mediaKind: .image,
            preferredFileName: "photo.jpg"
        )
        let id = photo.descriptor.id
        try drafts.claim(id: id)
        let entry = try await queue(
            photo.fileURLs, using: TransferViewModel(applicationSupportDirectory: root),
            in: outbox, access: ShareDraftLease(id: id, store: drafts)
        )
        XCTAssertEqual(entry.shareDraftID, id)
        XCTAssertFalse(entry.requiresOriginalFiles)
        XCTAssertEqual(entry.sourcePaths, photo.fileURLs.map(\.path))
        XCTAssertTrue(entry.sourceBookmarks.isEmpty)
        let cacheStore = try TransferCacheStore(applicationSupportDirectory: root, includeSharedDrafts: false)
        XCTAssertEqual(try cacheStore.summary(protecting: TransferCacheOwners(outbox: outbox)).totalBytes, 0)
    }

    @MainActor
    func testForgettingOneRoomCommitsOnceAndPreservesOtherRooms() async throws {
        let root = temporaryDirectory()
        let files = FileManager.default
        defer { try? files.removeItem(at: root) }
        let url = root.appendingPathComponent("index.json")
        let store = RememberedRoomOutboxStore(fileURL: url)
        let sender = TransferViewModel(applicationSupportDirectory: root)
        let controller = RememberedRoomOutboxController(store: store)
        let original = root.appendingPathComponent("original.txt")
        try Data([42]).write(to: original)
        let jobs = TransferCacheStore.manifestRoot(in: root).appendingPathComponent("jobs")
        var copies: [URL] = []
        for _ in 0..<3 {
            let entry = try await queue([original], using: sender, in: store)
            copies.append(jobs.appendingPathComponent("job-\(entry.jobID).cache"))
        }
        let other = try store.enqueue(
            relationshipID: "other", jobID: String(repeating: "b", count: 32),
            rootNames: ["other"], itemCount: 1, directoryCount: 0, totalBytes: 1
        )
        let offer = try XCTUnwrap(store.claimNext(relationshipID: "room"))
        guard case .blocked = await controller.removeAll(relationshipID: "room", sender: sender) else {
            return XCTFail("An outstanding offer must protect the whole room")
        }
        XCTAssertEqual(try store.entries().count, 4)
        XCTAssertTrue(copies.allSatisfy { files.fileExists(atPath: $0.path) })
        XCTAssertTrue(try store.markNeedsAttention(
            id: offer.id, message: "retry", expectedOfferID: try XCTUnwrap(offer.offerID)
        ))

        XCTAssertThrowsError(try store.removeAllInactive(
            relationshipID: "room", isSending: { $0 == offer.jobID }
        ))
        XCTAssertEqual(try store.entries().count, 4)

        // Notifications are posted on the main queue after the store lock is released.
        func flushChanges() async {
            await withCheckedContinuation { continuation in
                DispatchQueue.main.async { continuation.resume() }
            }
        }
        await flushChanges()
        var changes = 0
        let observer = NotificationCenter.default.publisher(for: RememberedRoomOutboxStore.didChange)
            .filter { ($0.object as? RememberedRoomOutboxStore) === store }
            .sink { _ in changes += 1 }
        defer { observer.cancel() }
        guard case .ready(nil) = await controller.removeAll(relationshipID: "room", sender: sender) else {
            return XCTFail("Inactive files should be removable together")
        }
        await flushChanges()
        XCTAssertEqual(changes, 1)
        XCTAssertEqual(try RememberedRoomOutboxStore(fileURL: url).entries(), [other])
        XCTAssertTrue(copies.allSatisfy { !files.fileExists(atPath: $0.path) })
        XCTAssertEqual(try Data(contentsOf: original), Data([42]))
    }

    @MainActor
    func testQueueRemovalKeepsPhotoUntilTheLastRoomReleasesIt() async throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let drafts = ShareDraftStore(rootDirectory: root.appendingPathComponent("drafts"))
        let photo = try drafts.stage(
            data: Data([23]), contentTypeIdentifier: "public.jpeg", mediaKind: .image,
            preferredFileName: "photo.jpg"
        )
        let id = photo.descriptor.id
        try drafts.claim(id: id)
        let store = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("index.json"))
        let sender = TransferViewModel(applicationSupportDirectory: root)
        let first = try await queue(
            photo.fileURLs, using: sender, in: store, access: ShareDraftLease(id: id, store: drafts)
        )
        let second = try store.enqueue(
            relationshipID: "other", jobID: String(repeating: "c", count: 32),
            sourcePaths: first.sourcePaths, shareDraftID: id, rootNames: first.rootNames,
            itemCount: 1, directoryCount: 0, totalBytes: 1
        )

        let removed = try XCTUnwrap(store.remove(id: first.id))
        try await sender.discardQueuedRoomManifestArtifacts([removed], store: store, draftStore: drafts)
        XCTAssertEqual(try Data(contentsOf: photo.fileURLs[0]), Data([23]))
        XCTAssertEqual(try store.entries(), [second])
        let last = try XCTUnwrap(store.remove(id: second.id))
        try await sender.discardQueuedRoomManifestArtifacts([last], store: store, draftStore: drafts)
        XCTAssertFalse(FileManager.default.fileExists(atPath: photo.fileURLs[0].path))
    }

    func testSevenDaysSinceCreationCannotBeExtendedByRetryOrLateDispatch() throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let url = root.appendingPathComponent("outbox.json")
        let created: Int64 = 10_000
        var now = created
        let store = RememberedRoomOutboxStore(fileURL: url, clockEpochMilliseconds: { now })
        let queued = try enqueue(store, "a")
        let retry = try enqueue(store, "b")
        let attention = try enqueue(store, "c")
        XCTAssertEqual(queued.millisecondsUntilExpiry(at: Int64.min), 604_800_000)
        XCTAssertEqual(queued.millisecondsUntilExpiry(at: Int64.max), 0)
        now += 604_800_000 - 1
        XCTAssertTrue(try store.markNeedsAttention(id: retry.id, message: "check"))
        XCTAssertTrue(try store.retry(id: retry.id))
        XCTAssertTrue(try store.markNeedsAttention(id: attention.id, message: "waiting"))
        let fresh = try enqueue(store, "d")
        let before = try store.refreshForExpiry()
        XCTAssertEqual(before.nextExpiryMilliseconds, 1)
        XCTAssertTrue(before.expired.isEmpty)

        now += 1
        let restored = RememberedRoomOutboxStore(fileURL: url, clockEpochMilliseconds: { now })
        XCTAssertFalse(try restored.retry(id: attention.id))
        XCTAssertEqual(try restored.claimNext(relationshipID: "room")?.id, fresh.id)
        let after = try restored.refreshForExpiry()
        XCTAssertEqual(Set(after.expired.map(\.id)), [queued.id, retry.id, attention.id])
        XCTAssertNil(after.nextExpiryMilliseconds)
        XCTAssertEqual(try store.entries().map(\.id), [fresh.id])
        XCTAssertTrue(try restored.refreshForExpiry().expired.isEmpty)
    }

    func testNewShareCannotExpireAQueuedPhotoBeforeTheOutboxDeadline() throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        var now = Date(timeIntervalSince1970: 1_800_000_000)
        let draftsURL = root.appendingPathComponent("drafts", isDirectory: true)
        let drafts = ShareDraftStore(rootDirectory: draftsURL, now: { now })
        let outbox = RememberedRoomOutboxStore(
            fileURL: root.appendingPathComponent("outbox.json"),
            clockEpochMilliseconds: { Int64(now.timeIntervalSince1970 * 1_000) }
        )
        let bytes = Data("photo".utf8)
        let photo = try drafts.stage(
            data: bytes, contentTypeIdentifier: "public.jpeg", mediaKind: .image,
            preferredFileName: "photo.jpg"
        )
        let id = photo.descriptor.id
        XCTAssertEqual(try drafts.claimPending()?.descriptor.id, id)
        let entry = try outbox.enqueue(
            relationshipID: "room",
            jobID: String(repeating: "a", count: 32),
            sourcePaths: photo.fileURLs.map(\.path),
            shareDraftID: id,
            rootNames: ["photo.jpg"],
            itemCount: 1,
            directoryCount: 0,
            totalBytes: UInt64(bytes.count)
        )

        // The Share extension can see the claim, but not the app's outbox.
        now.addTimeInterval(2 * ShareDraftStore.defaultTimeToLive)
        let shareExtension = ShareDraftStore(rootDirectory: draftsURL, now: { now })
        let next = try shareExtension.stage(
            data: Data([1]), contentTypeIdentifier: "public.jpeg", mediaKind: .image,
            preferredFileName: "another.jpg"
        )
        XCTAssertEqual(try drafts.pending()?.descriptor.id, next.descriptor.id)
        XCTAssertEqual(try outbox.entries().map(\.id), [entry.id])
        let local = UUID()
        let protected = try TransferCacheOwners(outbox: outbox, localDraftIDs: [local, nil]).drafts
        XCTAssertEqual(protected, [id, local])
        try drafts.reconcileCache(protectingDraftIDs: protected, protectingActivityIDs: [])
        let payload = try XCTUnwrap(drafts.load(id: id).fileURLs.first)
        XCTAssertEqual(try Data(contentsOf: payload), bytes)
        try drafts.cleanUnprotected(protectingDraftIDs: protected, protectingActivityIDs: [])
        XCTAssertEqual(try Data(contentsOf: payload), bytes)
        XCTAssertNil(try drafts.pending())

        // Simulate termination after pruning the index but before releasing files.
        let expiry = try XCTUnwrap(entry.expiryEpochMilliseconds)
        now = Date(timeIntervalSince1970: TimeInterval(expiry) / 1_000)
        XCTAssertEqual(try outbox.refreshForExpiry().expired.map(\.id), [entry.id])
        try drafts.reconcileCache(
            protectingDraftIDs: TransferCacheOwners(outbox: outbox).drafts,
            protectingActivityIDs: []
        )
        XCTAssertFalse(FileManager.default.fileExists(atPath: payload.path))
    }

    func testCorruptOutboxStopsCleanupBeforeItCanReleaseAnyDrafts() throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        let index = root.appendingPathComponent("outbox.json")
        let outbox = RememberedRoomOutboxStore(fileURL: index)
        XCTAssertTrue(try TransferCacheOwners(outbox: outbox).drafts.isEmpty)
        let drafts = ShareDraftStore(rootDirectory: root.appendingPathComponent("drafts"))
        let photo = try drafts.stage(
            data: Data([1]), contentTypeIdentifier: "public.jpeg", mediaKind: .image,
            preferredFileName: "photo.jpg"
        )
        try drafts.claim(id: photo.descriptor.id)
        try Data("truncated".utf8).write(to: index)
        XCTAssertThrowsError(try drafts.cleanUnprotected(
            protectingDraftIDs: TransferCacheOwners(outbox: outbox).drafts,
            protectingActivityIDs: []
        )) { error in
            guard case RememberedRoomOutboxError.corruptStore = error else {
                return XCTFail("Unexpected cleanup error \(error)")
            }
        }
        XCTAssertEqual(try drafts.load(id: photo.descriptor.id).descriptor.id, photo.descriptor.id)
    }

    func testReconciliationPreservesClaimsMadeAfterItsSnapshot() throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        var now = Date()
        let drafts = ShareDraftStore(rootDirectory: root, now: { now })
        let draft = try drafts.stage(
            data: Data([1]), contentTypeIdentifier: "public.jpeg", mediaKind: .image,
            preferredFileName: "photo.jpg"
        )
        let cutoff = now
        now.addTimeInterval(1)
        try drafts.claim(id: draft.descriptor.id, activityID: "new-send")
        try drafts.reconcileCache(
            protectingDraftIDs: [],
            protectingActivityIDs: [],
            createdBefore: cutoff
        )
        try drafts.cleanUnprotected(
            protectingDraftIDs: [],
            protectingActivityIDs: [],
            createdBefore: cutoff
        )
        XCTAssertNoThrow(try drafts.load(id: draft.descriptor.id))
        try drafts.reconcileCache(protectingDraftIDs: [], protectingActivityIDs: ["new-send"])
        XCTAssertNoThrow(try drafts.load(id: draft.descriptor.id))
        try drafts.reconcileCache(protectingDraftIDs: [], protectingActivityIDs: [])
        XCTAssertThrowsError(try drafts.load(id: draft.descriptor.id))
    }

    func testExpiredUnclaimedDraftDoesNotLeaveABrokenPendingMarker() throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        var now = Date()
        let drafts = ShareDraftStore(rootDirectory: root, now: { now })
        let old = try drafts.stage(
            data: Data([1]), contentTypeIdentifier: "public.jpeg", mediaKind: .image,
            preferredFileName: "expired.jpg"
        )
        now.addTimeInterval(ShareDraftStore.defaultTimeToLive + 1)
        try drafts.cleanupExpired()
        XCTAssertFalse(FileManager.default.fileExists(atPath: old.fileURLs[0].path))
        XCTAssertNil(try drafts.pending())
    }

    func testActiveOffersAndTransfersFinishBeforeExpiryCleanup() throws {
        let root = temporaryDirectory()
        defer { try? FileManager.default.removeItem(at: root) }
        var now: Int64 = 1_000
        let store = RememberedRoomOutboxStore(
            fileURL: root.appendingPathComponent("outbox.json"),
            clockEpochMilliseconds: { now }
        )
        _ = try enqueue(store, "a")
        _ = try enqueue(store, "b")
        let offering = try XCTUnwrap(store.claimNext(relationshipID: "room"))
        let sending = try XCTUnwrap(store.claimNext(relationshipID: "room"))
        XCTAssertTrue(try store.markTransferring(
            id: sending.id,
            offerID: try XCTUnwrap(sending.offerID),
            activityID: "active"
        ))
        now += RememberedRoomOutboxEntry.lifetimeMilliseconds
        let busy = try store.refreshForExpiry()
        XCTAssertEqual(busy.entries.count, 2)
        XCTAssertTrue(busy.expired.isEmpty)
        XCTAssertNil(busy.nextExpiryMilliseconds)
        XCTAssertTrue(try store.requeue(id: offering.id, offerID: try XCTUnwrap(offering.offerID)))
        XCTAssertNil(try store.claimNext(relationshipID: "room"))
        XCTAssertEqual(try store.refreshForExpiry().expired.map(\.id), [offering.id])
        XCTAssertEqual(try store.reconcileInterruptedAttempts(), 1)
        XCTAssertEqual(try store.refreshForExpiry().expired.map(\.id), [sending.id])
        XCTAssertTrue(try store.entries().isEmpty)
    }

    @MainActor
    func testLaunchRemovesAbandonedRecordsButKeepsQueuedJobsAndOriginalFiles() async throws {
        let root = temporaryDirectory()
        let files = FileManager.default
        defer { try? files.removeItem(at: root) }
        let outbox = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("index.json"))
        let original = root.appendingPathComponent("source.txt")
        let payload = Data("keep the source".utf8)
        try payload.write(to: original)
        let sender = TransferViewModel(applicationSupportDirectory: root)
        let orphan = try await queue([original], using: sender, in: outbox)
        let retained = try await queue([original], using: sender, in: outbox)
        _ = try outbox.remove(id: orphan.id) // Process ended before deleting artifacts.
        let manifest = TransferCacheStore.manifestRoot(in: root)
        let jobs = manifest.appendingPathComponent("jobs")
        func artifacts(_ id: String) throws -> [URL] {
            let record = jobs.appendingPathComponent("job-\(id).json")
            let copy = jobs.appendingPathComponent("job-\(id).cache")
            let session = manifest.appendingPathComponent("sessions/\(id)")
            let staging = jobs.appendingPathComponent(".envoix-staging/\(id)")
            let temporary = jobs.appendingPathComponent(".job-\(id).tmp")
            try files.createDirectory(at: staging, withIntermediateDirectories: true)
            try payload.write(to: staging.appendingPathComponent("provider"))
            try payload.write(to: temporary)
            try payload.write(to: session.appendingPathComponent("checkpoint"))
            return [record, copy, session, staging, temporary]
        }
        let abandoned = try artifacts(orphan.jobID)
        let kept = try artifacts(retained.jobID)
        let receive = manifest.appendingPathComponent("receives/\(orphan.jobID)")
        try files.createDirectory(at: receive, withIntermediateDirectories: true)
        let receipt = receive.appendingPathComponent("receipt")
        try payload.write(to: receipt)

        let cache = try TransferCacheStore(applicationSupportDirectory: root, includeSharedDrafts: false)
        let owners = try TransferCacheOwners(outbox: outbox)
        try cache.reconcileSources(protecting: owners, createdBefore: .distantPast)
        for url in abandoned + kept { XCTAssertTrue(files.fileExists(atPath: url.path)) }
        try cache.reconcileSources(protecting: owners, createdBefore: .distantFuture)
        for url in abandoned { XCTAssertFalse(files.fileExists(atPath: url.path), url.lastPathComponent) }
        for url in kept { XCTAssertTrue(files.fileExists(atPath: url.path), url.lastPathComponent) }
        XCTAssertEqual(try Data(contentsOf: original), payload)
        XCTAssertEqual(try Data(contentsOf: receipt), payload)
        XCTAssertEqual(try outbox.entries().map(\.jobID), [retained.jobID])
    }

    @MainActor
    func testLaunchKeepsUnreadableSessionAndDefersOrphanCleanup() throws {
        let root = temporaryDirectory()
        let files = FileManager.default
        defer { try? files.removeItem(at: root) }
        let manifest = TransferCacheStore.manifestRoot(in: root)
        let marker = manifest.appendingPathComponent("active-send.json")
        try files.createDirectory(at: marker, withIntermediateDirectories: true)
        let child = marker.appendingPathComponent("untouched")
        try Data([42]).write(to: child)
        let id = String(repeating: "b", count: 32)
        let copy = manifest.appendingPathComponent("jobs/job-\(id).cache")
        try files.createDirectory(at: copy, withIntermediateDirectories: true)
        let outbox = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("index.json"))
        let owners = try TransferCacheOwners(outbox: outbox)
        let cache = try TransferCacheStore(applicationSupportDirectory: root, includeSharedDrafts: false)
        XCTAssertThrowsError(try cache.reconcileSources(protecting: owners, createdBefore: .distantFuture))
        XCTAssertThrowsError(try cache.cleanUnprotected(protecting: owners, createdBefore: .distantFuture))
        XCTAssertThrowsError(try cache.discardSenderArtifacts(jobID: id))
        XCTAssertTrue(files.fileExists(atPath: child.path))
        XCTAssertTrue(files.fileExists(atPath: copy.path))
    }

    func testOnlyKnownProcessSessionMarkersAreRetired() throws {
        let root = temporaryDirectory()
        let files = FileManager.default
        defer { try? files.removeItem(at: root) }
        let manifest = TransferCacheStore.manifestRoot(in: root)
        try files.createDirectory(at: manifest, withIntermediateDirectories: true)
        let marker = manifest.appendingPathComponent("active-send.json")
        let outbox = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("index.json"))
        let owners = try TransferCacheOwners(outbox: outbox)
        let cache = try TransferCacheStore(applicationSupportDirectory: root, includeSharedDrafts: false)

        for value in [
            "incomplete",
            #"{"schemaVersion":2,"request":{"mode":"room","direction":"send"}}"#,
            #"{"schemaVersion":1,"request":{"mode":"future","direction":"send"}}"#,
            #"{"schemaVersion":1,"request":{"mode":"room","direction":"receive"}}"#,
        ] {
            let bytes = Data(value.utf8)
            try bytes.write(to: marker)
            XCTAssertThrowsError(try cache.reconcileSources(protecting: owners, createdBefore: .distantFuture))
            XCTAssertEqual(try Data(contentsOf: marker), bytes)
        }
        let receive = manifest.appendingPathComponent("active-receive.json")
        try Data(#"{"schemaVersion":1,"request":{"mode":"invite","direction":"send","invite":"expired"}}"#.utf8)
            .write(to: marker)
        try Data(#"{"schemaVersion":1,"request":{"mode":"room","direction":"receive"}}"#.utf8)
            .write(to: receive)
        try cache.reconcileSources(protecting: owners, createdBefore: .distantFuture)
        XCTAssertFalse(files.fileExists(atPath: marker.path))
        XCTAssertFalse(files.fileExists(atPath: receive.path))
    }

    func testSenderCleanupDoesNotFollowLinksOrRemoveUnexpectedTypes() throws {
        let root = temporaryDirectory()
        let files = FileManager.default
        defer { try? files.removeItem(at: root) }
        let manifest = TransferCacheStore.manifestRoot(in: root)
        let jobs = manifest.appendingPathComponent("jobs")
        let id = String(repeating: "d", count: 32)
        let unrelated = root.appendingPathComponent("originals")
        let original = unrelated.appendingPathComponent(id)
        let folder = jobs.appendingPathComponent("job-\(id).json")
        try files.createDirectory(at: original, withIntermediateDirectories: true)
        try files.createDirectory(at: folder, withIntermediateDirectories: true)
        let marker = original.appendingPathComponent("untouched")
        try Data([42]).write(to: marker)
        let link = jobs.appendingPathComponent(".job-\(id).tmp")
        try files.createSymbolicLink(at: link, withDestinationURL: marker)
        try files.createSymbolicLink(at: manifest.appendingPathComponent("sessions"), withDestinationURL: unrelated)
        try files.createSymbolicLink(at: jobs.appendingPathComponent(".envoix-staging"), withDestinationURL: unrelated)
        let foreignID = String(repeating: "E", count: 32)
        let foreign = jobs.appendingPathComponent("job-\(foreignID).json")
        try Data([1]).write(to: foreign)

        let outbox = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("index.json"))
        let owners = try TransferCacheOwners(outbox: outbox)
        let cache = try TransferCacheStore(applicationSupportDirectory: root, includeSharedDrafts: false)
        XCTAssertThrowsError(try cache.discardSenderArtifacts(jobID: "../originals"))
        let valid = jobs.appendingPathComponent("job-\(String(repeating: "a", count: 32)).json")
        try Data([42]).write(to: valid)
        XCTAssertThrowsError(try cache.discardSenderArtifacts(jobIDs: [
            String(repeating: "a", count: 32), "../originals"
        ]))
        XCTAssertTrue(files.fileExists(atPath: valid.path))
        try cache.discardSenderArtifacts(jobID: id)
        try cache.discardSenderArtifacts(jobID: foreignID.lowercased())
        try cache.reconcileSources(protecting: owners, createdBefore: .distantFuture)
        for url in [link, folder, marker, foreign] {
            XCTAssertTrue(files.fileExists(atPath: url.path), url.lastPathComponent)
        }
    }

    func testSenderCleanupStopsAtSymlinkedStoreRootsAndSessionMarkers() throws {
        let root = temporaryDirectory()
        let files = FileManager.default
        defer { try? files.removeItem(at: root) }
        let manifest = TransferCacheStore.manifestRoot(in: root)
        let jobs = manifest.appendingPathComponent("jobs")
        let source = root.appendingPathComponent("private")
        let id = String(repeating: "7", count: 32)
        let original = source.appendingPathComponent("job-\(id).json")
        try files.createDirectory(at: manifest, withIntermediateDirectories: true)
        try files.createDirectory(at: source, withIntermediateDirectories: true)
        let payload = Data(#"{"schemaVersion":1,"request":{"mode":"room","direction":"send"}}"#.utf8)
        try payload.write(to: original)
        let outbox = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("index.json"))
        let owners = try TransferCacheOwners(outbox: outbox)
        let cache = try TransferCacheStore(applicationSupportDirectory: root, includeSharedDrafts: false)

        try files.createSymbolicLink(at: jobs, withDestinationURL: source)
        XCTAssertThrowsError(try cache.reconcileSources(protecting: owners, createdBefore: .distantFuture))
        XCTAssertThrowsError(try cache.discardSenderArtifacts(jobID: id))
        XCTAssertEqual(try Data(contentsOf: original), payload)
        try files.removeItem(at: jobs)
        let marker = manifest.appendingPathComponent("active-send.json")
        try files.createSymbolicLink(at: marker, withDestinationURL: original)
        XCTAssertThrowsError(try cache.reconcileSources(protecting: owners, createdBefore: .distantFuture))
        XCTAssertTrue(files.fileExists(atPath: marker.path))
        XCTAssertEqual(try Data(contentsOf: original), payload)
    }

    func testSnapshotCleanupRequiresAnUnownedManagedDirectoryBeforeTheCutoff() throws {
        let root = temporaryDirectory()
        let files = FileManager.default
        defer { try? files.removeItem(at: root) }
        let jobs = TransferCacheStore.manifestRoot(in: root).appendingPathComponent("jobs")
        let outbox = RememberedRoomOutboxStore(fileURL: root.appendingPathComponent("index.json"))
        let entry = try enqueue(outbox, "a")
        let activeID = String(repeating: "b", count: 32)
        func cache(_ id: String, bytes: Int) throws -> URL {
            let path = jobs.appendingPathComponent("job-\(id).cache", isDirectory: true)
            try files.createDirectory(at: path, withIntermediateDirectories: true)
            try Data(repeating: 1, count: bytes).write(to: path.appendingPathComponent("1"))
            return path
        }
        let queued = try cache(entry.jobID, bytes: 3)
        let active = try cache(activeID, bytes: 5)
        let abandoned = try cache(String(repeating: "c", count: 32), bytes: 7)
        let unrelated = try cache("not-a-job", bytes: 1)
        let link = jobs.appendingPathComponent("job-\(String(repeating: "d", count: 32)).cache")
        try files.createSymbolicLink(at: link, withDestinationURL: unrelated)
        let regular = jobs.appendingPathComponent("job-\(String(repeating: "e", count: 32)).cache")
        try Data([42]).write(to: regular)
        let cacheStore = try TransferCacheStore(applicationSupportDirectory: root, includeSharedDrafts: false)
        let owners = try TransferCacheOwners(outbox: outbox, localJobIDs: [activeID])
        let summary = try cacheStore.summary(protecting: owners)
        XCTAssertEqual(summary.protectedBytes, 8)
        XCTAssertEqual(summary.removableBytes, 7)
        try cacheStore.reconcileSources(protecting: owners, createdBefore: .distantPast)
        XCTAssertTrue(files.fileExists(atPath: abandoned.path))
        try cacheStore.reconcileSources(protecting: owners, createdBefore: .distantFuture)
        XCTAssertFalse(files.fileExists(atPath: abandoned.path))
        XCTAssertTrue(files.fileExists(atPath: queued.path))
        XCTAssertTrue(files.fileExists(atPath: active.path))

        _ = try outbox.remove(id: entry.id)
        try cacheStore.cleanUnprotected(
            protecting: TransferCacheOwners(outbox: outbox, localJobIDs: [activeID]),
            createdBefore: .distantFuture
        )
        XCTAssertFalse(files.fileExists(atPath: queued.path))
        for url in [active, unrelated, regular, link] {
            XCTAssertTrue(files.fileExists(atPath: url.path))
        }
    }

    private func enqueue(
        _ store: RememberedRoomOutboxStore,
        _ digit: String
    ) throws -> RememberedRoomOutboxEntry {
        try store.enqueue(
            relationshipID: "room",
            jobID: String(repeating: digit, count: 32),
            rootNames: ["file"],
            itemCount: 1,
            directoryCount: 0,
            totalBytes: 1
        )
    }

    private func temporaryDirectory() -> URL {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("envoix-outbox-\(UUID().uuidString)", isDirectory: true)
        try? FileManager.default.createDirectory(
            at: root,
            withIntermediateDirectories: true
        )
        return root
    }
}

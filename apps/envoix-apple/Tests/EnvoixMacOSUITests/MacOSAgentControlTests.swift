import EnvoixCore
import XCTest
@testable import Envoix

final class MacOSAgentControlTests: XCTestCase {
    #if ENVOIX_SIGNED_VAULT_TEST
    func testSignedAppCanQueryLegacyGroupWithoutReadingAnySecret() throws {
        XCTAssertEqual(Bundle.main.bundleIdentifier, "com.envoix.app.hosted-tests")
        let vault = AppleApplicationVault(configuration: .macOSApplication())
        XCTAssertFalse(try vault.contains(reference: "probe_" + UUID().uuidString))
    }
    #endif

    func testRuntimeReleasesIsolatedStoreOnQuitWithoutCreatingASocket() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let config = FfiAgentHostConfiguration(
            stateDirectory: root.path,
            inboxDirectory: root.appendingPathComponent("inbox").path,
            controlEndpoint: root.appendingPathComponent("agent.sock").path,
            deviceName: "Test Mac",
            broker: defaultRendezvousBroker,
            relay: nil,
            credentialProtection: .appleKeychain
        )
        let open: @Sendable () throws -> FfiEnvoixRuntime = {
            try FfiEnvoixRuntime.open(
                configuration: config,
                vault: MemoryApplicationVault()
            )
        }
        let first = MacOSRuntimeClient(open: open)
        let second = MacOSRuntimeClient(open: open)
        let response = try await first.call(request: .diagnostics)
        guard case let .diagnostics(diagnostics) = response else {
            return XCTFail("Expected runtime diagnostics")
        }
        XCTAssertEqual(diagnostics.controlTransport, .inProcess)
        XCTAssertEqual(diagnostics.credentialProtection, .appleKeychain)
        XCTAssertFalse(FileManager.default.fileExists(atPath: config.controlEndpoint))
        do {
            _ = try await second.call(request: .status)
            XCTFail("A second runtime acquired the same store")
        } catch let FfiAgentHostError.Failed(code, _) {
            XCTAssertEqual(code, .stateAlreadyOwned)
        }
        await first.shutdown()
        _ = try await second.call(request: .status)
        await second.shutdown()
    }

    @MainActor
    func testStatusIsAvailableWithoutRegisteringALoginItem() async {
        let client = FakeMacOSAgentControlClient(response: .status(status: status()))
        let controller = MacOSAgentServiceController(controlClient: client)
        await controller.refresh()
        XCTAssertEqual(controller.connectionState, .ready(pairedDevices: 3))
        XCTAssertTrue(controller.isReady)
    }

    @MainActor
    func testStartupFailuresPreserveTheReasonForRecovery() async {
        let cases: [(FfiAgentHostErrorCode, MacOSAgentConnectionState)] = [
            (.stateAlreadyOwned, .stateOwned),
            (.unsupportedPersistentState, .incompatible),
            (.vaultPermissionDenied, .keychainPermission),
            (.vaultInteractionRequired, .keychainLocked),
            (.vaultUnavailable, .credentialUnavailable),
            (.vaultCorrupt, .credentialUnavailable),
        ]
        for (code, expected) in cases {
            let client = FakeMacOSAgentControlClient(error: FfiAgentHostError.Failed(code: code, reason: "fixture"))
            let controller = MacOSAgentServiceController(controlClient: client)
            await controller.refresh()
            XCTAssertEqual(controller.connectionState, expected)
            XCTAssertFalse(controller.isReady)
        }
    }

    @MainActor
    func testMissingEntitlementCannotOpenOrRestartAnEngineAfterQuit() async {
        let client = MacOSRuntimeClient(open: { throw MacOSAgentControlClientError.missingKeychainGroup })
        let controller = MacOSAgentServiceController(controlClient: client)
        await controller.refresh()
        XCTAssertEqual(controller.connectionState, .keychainPermission)
        await client.shutdown()
        await controller.refresh()
        XCTAssertEqual(controller.connectionState, .unavailable)
    }

    @MainActor
    func testUnexpectedResponseIsIncompatible() async {
        let client = FakeMacOSAgentControlClient(response: .devices(devices: []))
        let controller = MacOSAgentServiceController(controlClient: client)
        await controller.refresh()
        XCTAssertEqual(controller.connectionState, .incompatible)
    }

    @MainActor
    func testPairingCoordinatorUsesTypedHelperRequest() async throws {
        let client = FakeMacOSAgentControlClient(response: .devicePaired(
            device: FfiAgentDeviceSummary(
                id: "dev_wsl",
                label: "WSL",
                generation: 0,
                previousGeneration: nil,
                broker: "fixture-broker",
                relay: nil,
                needsRepair: false,
                routeRevision: 0,
                routeNeedsRepair: false
            )
        ))
        let coordinator = MacOSAgentPairingCoordinator(controlClient: client)

        let device = try await coordinator.joinPairing(
            label: "WSL",
            invitation: "123456-fixture-room",
            verificationCode: "654321"
        )

        XCTAssertEqual(device, DurablePairedDevice(id: "dev_wsl", label: "WSL"))
        let requests = await client.requests
        XCTAssertEqual(requests, [
            .joinPairing(pairing: FfiAgentPairingInput(
                label: "WSL",
                invitation: "123456-fixture-room",
                verificationCode: "654321"
            )),
        ])
    }

    @MainActor
    func testTransferControllerLoadsSortedHelperDevices() async {
        let client = FakeMacOSAgentControlClient(response: .devices(devices: [
            device(id: "dev_wsl", label: "WSL"),
            device(id: "dev_alpha", label: "Alpha"),
        ]))
        let controller = MacOSAgentTransferController(controlClient: client)

        await controller.refreshDevices()

        XCTAssertEqual(controller.devices, [
            MacOSAgentDevice(id: "dev_alpha", label: "Alpha"),
            MacOSAgentDevice(id: "dev_wsl", label: "WSL"),
        ])
        XCTAssertNil(controller.loadError)
        let requests = await client.requests
        XCTAssertEqual(requests, [.listDevices])
    }

    @MainActor
    func testSnapshotCannotHideSavedDevicesFailureOrDropLastList() async {
        let devices = FfiAgentResponse.devices(devices: [device(id: "fixture", label: "Paired")])
        let client = FakeMacOSAgentControlClient(response: devices)
        let controller = MacOSAgentTransferController(controlClient: client)
        await controller.refreshDevices()
        let known = controller.devices
        XCTAssertEqual(known.count, 1)

        await client.fail(with: FfiAgentHostError.Failed(code: .stateAlreadyOwned, reason: "fixture"))
        await controller.refreshDevices()
        XCTAssertEqual(controller.deviceStorageIssue, .busy)
        XCTAssertEqual(controller.devices, known)
        await client.respond(with: .snapshot(snapshot: snapshot(transfers: [], activePaths: [])))
        await controller.refreshSnapshot()
        XCTAssertTrue(controller.hasLoadedSnapshot)
        XCTAssertEqual(controller.deviceStorageIssue, .busy)

        await client.respond(with: devices)
        await controller.refreshDevices()
        XCTAssertNil(controller.deviceStorageIssue)
        XCTAssertEqual(controller.devices, known)
    }

    @MainActor
    func testTransferControllerCreatesTransferThroughHelper() async throws {
        let source = FileManager.default.temporaryDirectory
            .appendingPathComponent("envoix-agent-ui-\(UUID().uuidString).txt")
        try Data("helper transfer".utf8).write(to: source, options: .atomic)
        defer { try? FileManager.default.removeItem(at: source) }
        let transfer = FfiApplicationTransfer(
            id: "transfer_fixture",
            relationshipId: "dev_wsl",
            roomId: nil,
            contentId: "content_fixture",
            direction: .send,
            state: .queued,
            transferredBytes: 0,
            totalBytes: 15,
            failure: nil,
            rejection: nil
        )
        let client = FakeMacOSAgentControlClient(
            response: .transferCreated(transfer: transfer)
        )
        let controller = MacOSAgentTransferController(controlClient: client)

        let transferID = try await controller.createTransfer(
            deviceID: "dev_wsl",
            urls: [source]
        )

        XCTAssertEqual(transferID, "transfer_fixture")
        XCTAssertFalse(controller.isPreparing(deviceID: "dev_wsl"))
        XCTAssertEqual(controller.transfers, [transfer])
        XCTAssertTrue(controller.hasPendingTransfers)
        let requests = await client.requests
        XCTAssertEqual(requests, [
            .createTransfer(device: "dev_wsl", paths: [source.standardizedFileURL.path]),
        ])
    }

    @MainActor
    func testTransferControllerRejectsEmptySelectionBeforeCallingHelper() async {
        let client = FakeMacOSAgentControlClient(response: .devices(devices: []))
        let controller = MacOSAgentTransferController(controlClient: client)

        do {
            _ = try await controller.createTransfer(deviceID: "dev_wsl", urls: [])
            XCTFail("an empty transfer selection must fail")
        } catch OpenedSendFileError.unsupportedItem {
            // Expected: the helper must never see an empty CreateTransfer request.
        } catch {
            XCTFail("unexpected error: \(error)")
        }

        XCTAssertFalse(controller.isPreparing(deviceID: "dev_wsl"))
        let requests = await client.requests
        XCTAssertTrue(requests.isEmpty)
    }

    @MainActor
    func testTransferControllerLoadsAgentSnapshotAndPrioritizesPendingTransfers() async {
        let delivered = transfer(
            id: "transfer_delivered",
            state: .delivered,
            transferredBytes: 10,
            totalBytes: 10
        )
        let queued = transfer(
            id: "transfer_queued",
            state: .queued,
            transferredBytes: 0,
            totalBytes: 20
        )
        let path = FfiAgentTransferPath(
            transferId: queued.id,
            direction: .send,
            path: .relay
        )
        let telemetry = FfiAgentTransferTelemetry(
            transferId: queued.id,
            relationshipId: "dev_wsl",
            direction: .send,
            rootNames: ["fixture.bin"],
            itemCount: 1,
            directoryCount: 0,
            phase: .transferring,
            transferredBytes: 5,
            totalBytes: 20,
            currentBytesPerSecond: 10,
            averageBytesPerSecond: 8,
            etaSeconds: 2,
            sampledAtUnixMs: 1_757_066_400_000
        )
        let client = FakeMacOSAgentControlClient(response: .snapshot(
            snapshot: snapshot(
                transfers: [delivered, queued],
                activePaths: [path],
                telemetry: [telemetry]
            )
        ))
        let controller = MacOSAgentTransferController(controlClient: client)

        await controller.refreshSnapshot()

        XCTAssertTrue(controller.hasLoadedSnapshot)
        XCTAssertNil(controller.loadError)
        XCTAssertEqual(controller.transfers.map(\.id), [queued.id, delivered.id])
        XCTAssertEqual(controller.transfers(deviceID: "dev_wsl").count, 2)
        XCTAssertEqual(controller.activePath(transferID: queued.id), .relay)
        XCTAssertEqual(controller.transferTelemetry(transferID: queued.id), telemetry)
        XCTAssertEqual(controller.inboxDirectory, "/private/tmp/inbox")
        XCTAssertTrue(controller.hasPendingTransfers)
        let requests = await client.requests
        XCTAssertEqual(requests, [.snapshot(inboxLimit: 20)])
    }

    @MainActor
    func testTransferControllerUsesTypedHelperControlsAndAppliesResponses() async throws {
        let controls: [(FfiAgentRequest, FfiApplicationTransferState)] = [
            (.pauseTransfer(transferId: "transfer_fixture"), .paused),
            (.resumeTransfer(transferId: "transfer_fixture"), .connecting),
            (.recoverTransfer(transferId: "transfer_fixture"), .connecting),
            (.cancelTransfer(transferId: "transfer_fixture"), .canceled),
        ]

        for (request, expectedState) in controls {
            let updated = transfer(
                id: "transfer_fixture",
                state: expectedState,
                transferredBytes: 5,
                totalBytes: 20
            )
            let client = FakeMacOSAgentControlClient(response: .transfer(transfer: updated))
            let controller = MacOSAgentTransferController(controlClient: client)

            switch request {
            case .pauseTransfer:
                try await controller.pauseTransfer(id: updated.id)
            case .resumeTransfer:
                try await controller.resumeTransfer(id: updated.id)
            case .recoverTransfer:
                try await controller.retryTransfer(id: updated.id)
            case .cancelTransfer:
                try await controller.cancelTransfer(id: updated.id)
            default:
                return XCTFail("fixture contains an unsupported Transfer control")
            }

            XCTAssertEqual(controller.transfers, [updated])
            let requests = await client.requests
            XCTAssertEqual(requests, [request])
        }

        let removedID = "transfer_fixture"
        let removeClient = FakeMacOSAgentControlClient(
            response: .transferRemoved(transferId: removedID)
        )
        let removeController = MacOSAgentTransferController(controlClient: removeClient)

        try await removeController.removeTransfer(id: removedID)

        XCTAssertTrue(removeController.transfers.isEmpty)
        let removeRequests = await removeClient.requests
        XCTAssertEqual(removeRequests, [.removeTransfer(transferId: removedID)])
    }

    @MainActor
    func testTransferControllerChangesInboxThroughHelper() async throws {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("envoix-inbox-\(UUID().uuidString)")
        try FileManager.default.createDirectory(
            at: directory,
            withIntermediateDirectories: true
        )
        defer { try? FileManager.default.removeItem(at: directory) }
        let client = FakeMacOSAgentControlClient(response: .preferencesUpdated(
            preferences: FfiAgentPreferences(
                version: 1,
                inboxDirectory: directory.path
            )
        ))
        let controller = MacOSAgentTransferController(controlClient: client)

        try await controller.setInboxDirectory(directory)

        XCTAssertEqual(controller.inboxDirectory, directory.path)
        let requests = await client.requests
        XCTAssertEqual(requests, [.setInboxDirectory(path: directory.path)])
    }

    func testAgentTransferPresentationExplainsQueuedAndDeliveryStates() {
        let queued = transfer(
            id: "transfer_queued",
            state: .queued,
            transferredBytes: 0,
            totalBytes: 20
        )
        let awaitingProof = transfer(
            id: "transfer_proof",
            state: .awaitingDeliveryProof,
            transferredBytes: 20,
            totalBytes: 20
        )

        XCTAssertEqual(
            MacOSAgentTransferPresentationPolicy.stateText(queued, language: "zh-Hans"),
            "等待发送"
        )
        XCTAssertTrue(
            MacOSAgentTransferPresentationPolicy.detail(queued, language: "en")?
                .contains("retries while the app is open") == true
        )
        XCTAssertTrue(MacOSAgentTransferPresentationPolicy.showsProgress(awaitingProof.state))
        XCTAssertFalse(
            MacOSAgentTransferPresentationPolicy.isTerminal(awaitingProof.state)
        )
        XCTAssertEqual(
            MacOSAgentTransferPresentationPolicy.pathText(.lan, language: "zh-Hans"),
            "局域网"
        )
        XCTAssertEqual(
            MacOSAgentTransferPresentationPolicy.phaseText(.saving, language: "zh-Hans"),
            "正在保存"
        )
    }

    private func device(id: String, label: String) -> FfiAgentDeviceSummary {
        FfiAgentDeviceSummary(
            id: id,
            label: label,
            generation: 0,
            previousGeneration: nil,
            broker: "fixture-broker",
            relay: nil,
            needsRepair: false,
            routeRevision: 0,
            routeNeedsRepair: false
        )
    }

    private func transfer(
        id: String,
        state: FfiApplicationTransferState,
        transferredBytes: UInt64,
        totalBytes: UInt64
    ) -> FfiApplicationTransfer {
        FfiApplicationTransfer(
            id: id,
            relationshipId: "dev_wsl",
            roomId: nil,
            contentId: "content_\(id)",
            direction: .send,
            state: state,
            transferredBytes: transferredBytes,
            totalBytes: totalBytes,
            failure: nil,
            rejection: nil
        )
    }

    private func snapshot(
        transfers: [FfiApplicationTransfer],
        activePaths: [FfiAgentTransferPath],
        telemetry: [FfiAgentTransferTelemetry] = []
    ) -> FfiAgentSnapshot {
        FfiAgentSnapshot(
            status: status(),
            engine: FfiApplicationSnapshot(
                contractVersion: expectedApplicationContractVersion,
                lastSequence: 2,
                capabilities: FfiPlatformCapabilities(values: []),
                devices: [],
                relationships: [],
                rooms: [],
                transfers: transfers
            ),
            inbox: [],
            activePaths: activePaths,
            telemetry: telemetry,
            pendingOffers: [],
            eventCursor: FfiAgentEventCursor(instanceId: "agent_fixture", sequence: 2)
        )
    }

    private func status() -> FfiAgentStatus {
        FfiAgentStatus(
            protocolVersion: expectedAgentProtocolVersion,
            pid: 42,
            deviceName: "Mac",
            stateDirectory: "/private/tmp/state",
            inboxDirectory: "/private/tmp/inbox",
            broker: defaultRendezvousBroker,
            relay: defaultRelayURL,
            pairedDevices: 3,
            activeReceivers: 0,
            activePairings: 0,
            activePaths: 0,
            pendingOffers: 0
        )
    }
}

private actor FakeMacOSAgentControlClient:
    MacOSRuntimeControlling, FfiAgentControlClientProtocol
{
    private var response: FfiAgentResponse?
    private var error: Error?
    private(set) var requests: [FfiAgentRequest] = []

    init(response: FfiAgentResponse) {
        self.response = response
        error = nil
    }

    init(error: Error) {
        response = nil
        self.error = error
    }

    func fail(with error: Error) {
        self.error = error
        response = nil
    }

    func respond(with response: FfiAgentResponse) {
        self.response = response
        error = nil
    }

    var callCount: Int {
        requests.count
    }

    func shutdown() async {}

    func call(request: FfiAgentRequest) async throws -> FfiAgentResponse {
        requests.append(request)
        if let error {
            throw error
        }
        return try XCTUnwrap(response)
    }
}

#if os(macOS)
import Combine
import EnvoixCore
import Foundation
import Security

protocol MacOSRuntimeControlling: AnyObject, Sendable {
    func call(request: FfiAgentRequest) async throws -> FfiAgentResponse
    func shutdown() async
}

enum MacOSAgentControlClientError: Error, Equatable {
    case unavailable
    case missingKeychainGroup
}

enum MacOSAgentPairingError: LocalizedError, Equatable {
    case unexpectedResponse
    case rejected(code: String, reason: String)

    var errorDescription: String? {
        switch self {
        case .unexpectedResponse:
            return "The transfer engine returned an incompatible pairing response."
        case let .rejected(code, reason):
            return "Agent \(code): \(reason)"
        }
    }
}

/// One owner for all windows. Opening the store and accessing Keychain stay off
/// the main actor. A failed open never falls back to another credential store.
actor MacOSRuntimeClient: MacOSRuntimeControlling {
    private var runtime: FfiEnvoixRuntime?
    private var stopped = false
    private let open: @Sendable () throws -> FfiEnvoixRuntime

    init(open: @escaping @Sendable () throws -> FfiEnvoixRuntime = {
        guard coreMatchesExpectedRoomControlContract(envoixCoreInfo()) else {
            throw MacOSAgentBoundaryError.incompatibleCore
        }
        // A signed test host must never open the user's production state.
        guard Bundle.main.bundleIdentifier == "com.envoix.app",
              let task = SecTaskCreateFromSelf(nil),
              let groups = SecTaskCopyValueForEntitlement(
                task, "keychain-access-groups" as CFString, nil
              ) as? [String],
              groups.contains(AppleApplicationVault.engineAccessGroup) else {
            throw MacOSAgentControlClientError.missingKeychainGroup
        }
        return try FfiEnvoixRuntime.open(
            configuration: MacOSAgentBoundary.hostConfiguration(),
            vault: AppleApplicationVault(configuration: .macOSApplication())
        )
    }) {
        self.open = open
    }

    func call(request: FfiAgentRequest) async throws -> FfiAgentResponse {
        guard !stopped else { throw MacOSAgentControlClientError.unavailable }
        if runtime == nil { runtime = try open() }
        guard let engine = runtime else { throw MacOSAgentControlClientError.unavailable }
        return try await engine.call(request: request)
    }

    func shutdown() async {
        stopped = true
        await runtime?.shutdown()
        runtime = nil
    }
}

@MainActor
final class MacOSAgentPairingCoordinator: DurablePairingCoordinating {
    private let controlClient: MacOSRuntimeControlling

    init(controlClient: MacOSRuntimeControlling) {
        self.controlClient = controlClient
    }

    func joinPairing(
        label: String,
        invitation: String,
        verificationCode: String
    ) async throws -> DurablePairedDevice {
        let response = try await controlClient.call(request: .joinPairing(
            pairing: FfiAgentPairingInput(
                label: label,
                invitation: invitation,
                verificationCode: verificationCode
            )
        ))
        switch response {
        case let .devicePaired(device):
            return DurablePairedDevice(id: device.id, label: device.label)
        case let .error(code, message):
            throw MacOSAgentPairingError.rejected(code: code, reason: message)
        default:
            throw MacOSAgentPairingError.unexpectedResponse
        }
    }
}

struct MacOSAgentDevice: Equatable, Identifiable {
    let id: String
    let label: String
    let needsRepair: Bool
    let routeRevision: UInt64
    let routeNeedsRepair: Bool

    init(
        id: String,
        label: String,
        needsRepair: Bool = false,
        routeRevision: UInt64 = 0,
        routeNeedsRepair: Bool = false
    ) {
        self.id = id
        self.label = label
        self.needsRepair = needsRepair
        self.routeRevision = routeRevision
        self.routeNeedsRepair = routeNeedsRepair
    }
}

enum MacOSAgentTransferError: LocalizedError, Equatable {
    case alreadyPreparing
    case unexpectedResponse
    case rejected(code: String, reason: String)

    var errorDescription: String? {
        switch self {
        case .alreadyPreparing:
            return "A transfer for this device is already being prepared."
        case .unexpectedResponse:
            return "The transfer engine returned an incompatible transfer response."
        case let .rejected(code, reason):
            return "Agent \(code): \(reason)"
        }
    }
}

@MainActor
final class MacOSAgentTransferController: ObservableObject {
    @Published private(set) var devices: [MacOSAgentDevice] = []
    @Published private(set) var transfers: [FfiApplicationTransfer] = []
    @Published private(set) var activePaths: [FfiAgentTransferPath] = []
    @Published private(set) var telemetry: [FfiAgentTransferTelemetry] = []
    @Published private(set) var inboxDirectory: String?
    @Published private(set) var preparingDeviceIDs = Set<String>()
    @Published private(set) var hasLoadedSnapshot = false
    @Published private(set) var loadError: String?
    @Published private(set) var deviceStorageIssue: RememberedStorageIssue?

    private static let snapshotInboxLimit: UInt64 = 20

    private let controlClient: MacOSRuntimeControlling
    private var isRefreshingSnapshot = false
    private var nextTransferObservationOrder: UInt64 = 0
    private var transferObservationOrder: [String: UInt64] = [:]

    init(controlClient: MacOSRuntimeControlling) {
        self.controlClient = controlClient
    }

    func isPreparing(deviceID: String) -> Bool {
        preparingDeviceIDs.contains(deviceID)
    }

    func transfers(deviceID: String) -> [FfiApplicationTransfer] {
        transfers.filter { $0.relationshipId == deviceID }
    }

    func activePath(transferID: String) -> FfiAgentPathKind? {
        activePaths.first { $0.transferId == transferID }?.path
    }

    func transferTelemetry(transferID: String) -> FfiAgentTransferTelemetry? {
        telemetry.first { $0.transferId == transferID }
    }

    func telemetry(deviceID: String) -> [FfiAgentTransferTelemetry] {
        telemetry.filter { $0.relationshipId == deviceID }
    }

    var hasPendingTransfers: Bool {
        !telemetry.isEmpty || transfers.contains { !Self.isTerminal($0.state) }
    }

    func refresh() async {
        await refreshDevices()
        await refreshSnapshot()
    }

    func refreshDevices() async {
        do {
            let response = try await controlClient.call(request: .listDevices)
            guard case let .devices(agentDevices) = response else {
                throw MacOSAgentTransferError.unexpectedResponse
            }
            devices = agentDevices
                .map {
                    MacOSAgentDevice(
                        id: $0.id,
                        label: $0.label,
                        needsRepair: $0.needsRepair,
                        routeRevision: $0.routeRevision,
                        routeNeedsRepair: $0.routeNeedsRepair
                    )
                }
                .sorted {
                    $0.label.localizedCaseInsensitiveCompare($1.label) == .orderedAscending
                }
            deviceStorageIssue = nil
        } catch {
            // A transfer snapshot cannot clear a failure to read the device list.
            deviceStorageIssue = RememberedStorageIssue(error)
        }
    }

    func refreshSnapshot() async {
        guard !isRefreshingSnapshot else { return }
        isRefreshingSnapshot = true
        defer { isRefreshingSnapshot = false }

        do {
            let response = try await controlClient.call(request: .snapshot(
                inboxLimit: Self.snapshotInboxLimit
            ))
            guard case let .snapshot(snapshot) = response else {
                throw MacOSAgentTransferError.unexpectedResponse
            }
            replaceTransfers(snapshot.engine.transfers)
            activePaths = snapshot.activePaths
            telemetry = snapshot.telemetry
            inboxDirectory = snapshot.status.inboxDirectory
            hasLoadedSnapshot = true
            loadError = nil
        } catch {
            // Keep the last coherent snapshot visible during a transient refresh failure.
            loadError = error.localizedDescription
        }
    }

    func createTransfer(deviceID: String, urls: [URL]) async throws -> String {
        guard preparingDeviceIDs.insert(deviceID).inserted else {
            throw MacOSAgentTransferError.alreadyPreparing
        }
        defer { preparingDeviceIDs.remove(deviceID) }

        let accesses = urls.map(SecurityScopedResourceAccess.init)
        defer { withExtendedLifetime(accesses) {} }
        for access in accesses {
            guard access.isActive
                    || FileManager.default.isReadableFile(atPath: access.url.path) else {
                throw OpenedSendFileError.inaccessible
            }
        }
        let paths = try validatedOpenedSendURLs(urls).map(\.path)
        let response = try await controlClient.call(request: .createTransfer(
            device: deviceID,
            paths: paths
        ))
        switch response {
        case let .transferCreated(transfer):
            replaceTransfers(upserting: transfer)
            return transfer.id
        case let .error(code, message):
            throw MacOSAgentTransferError.rejected(code: code, reason: message)
        default:
            throw MacOSAgentTransferError.unexpectedResponse
        }
    }

    func pauseTransfer(id: String) async throws {
        try await updateTransfer(request: .pauseTransfer(transferId: id))
    }

    func resumeTransfer(id: String) async throws {
        try await updateTransfer(request: .resumeTransfer(transferId: id))
    }

    func retryTransfer(id: String) async throws {
        try await updateTransfer(request: .recoverTransfer(transferId: id))
    }

    func cancelTransfer(id: String) async throws {
        try await updateTransfer(request: .cancelTransfer(transferId: id))
    }

    func removeTransfer(id: String) async throws {
        let response = try await controlClient.call(
            request: .removeTransfer(transferId: id)
        )
        switch response {
        case let .transferRemoved(removedID) where removedID == id:
            replaceTransfers(transfers.filter { $0.id != id })
        case let .error(code, message):
            throw MacOSAgentTransferError.rejected(code: code, reason: message)
        default:
            throw MacOSAgentTransferError.unexpectedResponse
        }
    }

    func setInboxDirectory(_ url: URL) async throws {
        let access = SecurityScopedResourceAccess(url: url)
        defer { withExtendedLifetime(access) {} }
        guard access.isActive
                || FileManager.default.isReadableFile(atPath: access.url.path) else {
            throw OpenedSendFileError.inaccessible
        }
        let response = try await controlClient.call(
            request: .setInboxDirectory(path: access.url.path)
        )
        switch response {
        case let .preferencesUpdated(preferences):
            inboxDirectory = preferences.inboxDirectory
        case let .error(code, message):
            throw MacOSAgentTransferError.rejected(code: code, reason: message)
        default:
            throw MacOSAgentTransferError.unexpectedResponse
        }
    }

    private func updateTransfer(request: FfiAgentRequest) async throws {
        let response = try await controlClient.call(request: request)
        switch response {
        case let .transfer(transfer):
            replaceTransfers(upserting: transfer)
        case let .error(code, message):
            throw MacOSAgentTransferError.rejected(code: code, reason: message)
        default:
            throw MacOSAgentTransferError.unexpectedResponse
        }
    }

    private func replaceTransfers(upserting transfer: FfiApplicationTransfer) {
        var updated = transfers.filter { $0.id != transfer.id }
        updated.append(transfer)
        replaceTransfers(updated)
    }

    private func replaceTransfers(_ updated: [FfiApplicationTransfer]) {
        let liveIDs = Set(updated.map(\.id))
        transferObservationOrder = transferObservationOrder.filter {
            liveIDs.contains($0.key)
        }
        for transfer in updated where transferObservationOrder[transfer.id] == nil {
            nextTransferObservationOrder &+= 1
            transferObservationOrder[transfer.id] = nextTransferObservationOrder
        }
        transfers = updated.sorted { left, right in
            let leftTerminal = Self.isTerminal(left.state)
            let rightTerminal = Self.isTerminal(right.state)
            if leftTerminal != rightTerminal { return !leftTerminal }
            let leftOrder = transferObservationOrder[left.id] ?? 0
            let rightOrder = transferObservationOrder[right.id] ?? 0
            if leftOrder != rightOrder { return leftOrder > rightOrder }
            return left.id < right.id
        }
    }

    private static func isTerminal(_ state: FfiApplicationTransferState) -> Bool {
        switch state {
        case .delivered, .rejected, .failed, .canceled:
            return true
        case .offered, .queued, .connecting, .transferring, .paused,
             .awaitingDeliveryProof:
            return false
        }
    }
}

enum MacOSAgentConnectionState: Equatable {
    case idle
    case checking
    case ready(pairedDevices: UInt64)
    case unavailable
    case incompatible
    case stateOwned
    case keychainPermission
    case keychainLocked
    case credentialUnavailable
}

@MainActor
final class MacOSAgentServiceController: ObservableObject {
    @Published private(set) var connectionState: MacOSAgentConnectionState = .idle
    private let controlClient: MacOSRuntimeControlling
    private var generation = 0

    init(controlClient: MacOSRuntimeControlling) {
        self.controlClient = controlClient
    }

    var isReady: Bool {
        if case .ready = connectionState { return true }
        return false
    }

    func refresh() async {
        generation += 1
        let current = generation
        connectionState = .checking
        let result: MacOSAgentConnectionState
        do {
            let response = try await controlClient.call(request: .status)
            if case let .status(status) = response,
               status.protocolVersion == expectedAgentProtocolVersion {
                result = .ready(pairedDevices: status.pairedDevices)
            } else {
                result = .incompatible
            }
        } catch MacOSAgentControlClientError.missingKeychainGroup {
            result = .keychainPermission
        } catch MacOSAgentBoundaryError.incompatibleCore {
            result = .incompatible
        } catch let FfiAgentHostError.Failed(code, _) {
            switch code {
            case .stateAlreadyOwned: result = .stateOwned
            case .unsupportedPersistentState: result = .incompatible
            case .vaultPermissionDenied: result = .keychainPermission
            case .vaultInteractionRequired: result = .keychainLocked
            case .vaultUnavailable, .vaultCorrupt, .vaultCanceled: result = .credentialUnavailable
            default: result = .unavailable
            }
        } catch {
            result = .unavailable
        }
        if generation == current { connectionState = result }
    }
}
#endif

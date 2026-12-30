import EnvoixCore
import SwiftUI
#if os(iOS)
import UniformTypeIdentifiers
import UIKit
#endif

/// Only the iOS app's private temporary directory is eligible for a
/// cold-start sweep. The macOS temporary directory may host other processes.
enum BrowserShareWorkspace {
    private static let prefix = "envoix-browser-"

    static func makeRoot(in directory: URL = FileManager.default.temporaryDirectory) -> URL {
        directory.appendingPathComponent(prefix + UUID().uuidString, isDirectory: true)
    }

    #if os(iOS)
    @discardableResult
    static func cleanAtLaunch(in directory: URL = FileManager.default.temporaryDirectory) -> Task<Void, Never> {
        // Snapshot names before the first scene can create a new selection.
        let names = (try? FileManager.default.contentsOfDirectory(atPath: directory.path)) ?? []
        return Task.detached(priority: .utility) {
            for name in names where name.hasPrefix(prefix) {
                guard let id = UUID(uuidString: String(name.dropFirst(prefix.count))),
                      name == prefix + id.uuidString else { continue }
                let root = directory.appendingPathComponent(name, isDirectory: true)
                let values = try? root.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
                guard values?.isDirectory == true, values?.isSymbolicLink == false else { continue }
                try? FileManager.default.removeItem(at: root)
            }
        }
    }
    #endif
}

/// The browser gets its own selection. A pending native send or inbound
/// share-extension draft must never be published by opening this sheet.
struct BrowserShareView: View {
    @StateObject private var draft = TransferViewModel(browserShareOnly: true)

    var body: some View {
        SendView(viewModel: draft)
            #if os(macOS)
            .frame(minWidth: 420, minHeight: 540)
            #endif
    }
}

@MainActor
final class BrowserShareSession: ObservableObject {
    @Published private(set) var handle: FfiWebShareV2?
    @Published private(set) var starting = false
    @Published private(set) var failed = false
    @Published private(set) var ended = false
    private var startup: Task<Void, Never>?

    var isActive: Bool { starting || handle != nil }

    func start(draft: TransferViewModel, address: String) {
        guard !isActive, !address.isEmpty else { return }
        starting = true
        failed = false
        ended = false
        startup = Task { [weak self] in
            guard !Task.isCancelled else { return }
            do {
                let share = try await draft.startBrowserShare(address: address)
                guard !Task.isCancelled, let self else {
                    share.stop()
                    return
                }
                self.handle = share
            } catch {
                guard !Task.isCancelled else { return }
                self?.failed = true
            }
            self?.starting = false
            self?.startup = nil
        }
    }

    func stop() {
        guard isActive else { return }
        startup?.cancel()
        startup = nil
        starting = false
        handle?.stop()
        handle = nil
        ended = true
    }
}

struct BrowserSharePanel: View {
    @Environment(\.appLanguage) private var language
    @Environment(\.scenePhase) private var scenePhase
    @ObservedObject var session: BrowserShareSession
    @ObservedObject var draft: TransferViewModel
    let isImporting: Bool

    @State private var addresses: [String] = []
    @State private var address = ""
    @State private var expired = false

    var body: some View {
        VStack(spacing: 12) {
            if let handle = session.handle {
                link(handle)
            } else if session.starting {
                ProgressView()
            } else {
                setup
            }
            if session.isActive {
                Button(role: .destructive, action: session.stop) {
                    Label(text("stop"), systemImage: "stop.circle")
                        .frame(maxWidth: .infinity, minHeight: 36)
                }
                .buttonStyle(.bordered)
                .accessibilityIdentifier("browser_share_stop")
            }
        }
        .padding(16)
        .frame(maxWidth: .infinity)
        .background(Theme.surface, in: RoundedRectangle(cornerRadius: Theme.cardRadius))
        .onAppear(perform: refresh)
        .onDisappear(perform: session.stop)
        .onChange(of: scenePhase) { phase in
            if phase == .background { session.stop() }
            if phase == .active, !session.isActive { refresh() }
        }
    }

    @ViewBuilder private var setup: some View {
        if session.failed {
            Text(text("failed")).foregroundStyle(Theme.danger)
        } else if session.ended {
            Text(text("ended")).foregroundStyle(Theme.muted)
        }
        Label(text("hint"), systemImage: "exclamationmark.shield")
            .font(.footnote)
            .fixedSize(horizontal: false, vertical: true)
        if addresses.isEmpty {
            Text(text("offline")).font(.footnote)
        } else {
            Picker(text("address"), selection: $address) {
                if addresses.count > 1 { Text(text("choose")).tag("") }
                ForEach(addresses, id: \.self) { Text(verbatim: $0).tag($0) }
            }
            .pickerStyle(.menu)
            .accessibilityIdentifier("browser_share_address")
        }
        Button(action: refresh) {
            Label(text("refresh"), systemImage: "arrow.clockwise")
        }
        .buttonStyle(.borderless)
        if draft.isManifestSelectionReady, draft.preparedInventorySummary?.fileCount == 0 {
            Text(text("empty")).font(.footnote)
        }
        Button {
            expired = false
            session.start(draft: draft, address: address)
        } label: {
            Label(text("start"), systemImage: "qrcode")
                .frame(maxWidth: .infinity, minHeight: 36)
        }
        .buttonStyle(.borderedProminent)
        .tint(Theme.accentStrong)
        .disabled(
            address.isEmpty || isImporting || draft.isBusy || !draft.isManifestSelectionReady
                || (draft.preparedInventorySummary?.fileCount ?? 0) == 0
        )
        .accessibilityIdentifier("browser_share_start")
    }

    private func link(_ handle: FfiWebShareV2) -> some View {
        let url = handle.url()
        let expiry = Date(timeIntervalSince1970: TimeInterval(handle.expiresUnixMs()) / 1000)
        return VStack(spacing: 10) {
            if expired {
                Text(text("draining"))
            } else {
                Text(text("scan")).font(.headline)
                if let image = QRCode.image(from: url) {
                    QRCard(image: image, size: 184)
                        .privacySensitive()
                        .accessibilityLabel(text("scan"))
                        .accessibilityIdentifier("browser_share_qr")
                }
                Text(verbatim: url)
                    .font(.footnote.monospaced())
                    .fixedSize(horizontal: false, vertical: true)
                    .multilineTextAlignment(.center)
                    .privacySensitive()
                    .accessibilityIdentifier("browser_share_url")
                Button {
                    let copied = AppText.localized("transfer.pairing.link_copied", language: language)
                    #if os(iOS)
                    UIPasteboard.general.setItems(
                        [[UTType.utf8PlainText.identifier: url]],
                        options: [.localOnly: true, .expirationDate: expiry]
                    )
                    ToastCenter.shared.show(copied)
                    #else
                    copyWithToast(url, copied, language: language)
                    #endif
                } label: {
                    Label(
                        AppText.localized("transfer.pairing.copy_link", language: language),
                        systemImage: "doc.on.doc"
                    )
                }
                .buttonStyle(.bordered)
                Text(String(format: text("expires"), expiry.formatted(date: .omitted, time: .standard)))
                    .font(.subheadline.monospacedDigit())
            }
            Text(text("closing"))
                .font(.footnote)
                .foregroundStyle(Theme.muted)
        }
        .task(id: ObjectIdentifier(handle)) {
            while !Task.isCancelled, session.handle === handle {
                if !handle.isRunning() {
                    session.stop()
                    return
                }
                if !expired, Date() >= expiry { expired = true }
                try? await Task.sleep(for: .seconds(1))
            }
        }
    }

    private func refresh() {
        addresses = (try? webShareAddresses()) ?? []
        if !addresses.contains(address) {
            address = addresses.count == 1 ? addresses[0] : ""
        }
    }

    private func text(_ key: String) -> String {
        AppText.localized("browser_share.\(key)", language: language)
    }
}

import SwiftUI
#if os(macOS)
import AppKit
#endif
import UniformTypeIdentifiers
import EnvoixCore

func sendSelectionContainsDirectory(_ urls: [URL]) -> Bool {
    guard urls.count == 1, let url = urls.first else { return false }
    let values = try? url.resourceValues(forKeys: [.isDirectoryKey])
    return values?.isDirectory == true
}

struct SendSelectionSnapshot {
    var items: [URL] = []
    var sourceAccess: AnyObject?
    var pendingSelectionID: UUID?
}

enum SendSelectionPresentationPolicy {
    static func showsTransferStatus(hasTransferActivity: Bool) -> Bool {
        hasTransferActivity
    }
}

struct SendView: View {
    private enum ImportedSelectionKind {
        case any
        case files
        case folders
    }

    #if os(iOS)
    private static let mobileScrollBottomClearance: CGFloat = 32
    #endif

    @Environment(\.appLanguage) private var uiLanguage
    @EnvironmentObject private var model: AppModel
    @ObservedObject var viewModel: TransferViewModel
    private var browserShareOnly: Bool { viewModel.browserShareRoot != nil }
    @StateObject private var browserShare = BrowserShareSession()
    @State private var selectedItems: [URL]
    @State private var token = ""
    @AppStorage("envoix.concurrentTransfers") private var concurrentTransfers = true
    @AppStorage("envoix.language") private var language = "en"
    @AppStorage("envoix.serverURL") private var serverURL = ""
    @AppStorage("envoix.relayURL") private var relayURL = ""
    @AppStorage("envoix.candidatesAllow") private var candidatesAllow = ""
    @AppStorage("envoix.candidatesDeny") private var candidatesDeny = ""
    @AppStorage("envoix.speedLimit") private var speedLimit = 40
    @State private var invite: String = ""
    @State private var pairingInvite: FfiPairingInvite?
    @State private var roomQRCodeImage: PlatformImage?
    @State private var roomQRCodePayload = ""
    @State private var mode: PairingMode = .room
    #if os(macOS)
    @State private var rememberedPeers: [RememberedPeerSummary] = []
    @State private var selectedRememberedPeer: RememberedPeerSummary?
    #endif
    @State private var rememberAfterPairing = false
    @State private var rememberLabel = ""
    @State private var pairingPanel: PairingPanelMode = .show
    @State private var dropTargeted = false
    @State private var filePathInput = ""
    @State private var isFileImporterPresented = false
    @State private var isQRScannerPresented = false
    @State private var selectedSourceAccess: AnyObject?
    @State private var selectedPendingSelectionID: UUID?
    @State private var didApplyInitialPairingInput = false
    @State private var pendingRoomOfferID: String?
    @State private var isQueueingRememberedRoom = false
    @StateObject private var nearbyInviteDelivery = NearbyInviteDeliveryController()
    private let initialPairingInput: String?
    private let nearbySelection: NearbyPairingSelection?
    private let nearbyInviteOffer: NearbyInviteOffer?
    private let roomControlOffer: ((
        RoomControlTransferOffer,
        @escaping (Bool) -> Void
    ) -> Void)?
    private let roomControlEndpoint: RoomControlEndpoint?
    private let rememberedRoomRelationshipID: String?
    private let onRoomOfferPendingChange: ((Bool) -> Void)?
    private let onRememberedRoomQueued: (() -> Void)?
    private let onInitialPairingInputConsumed: (() -> Void)?
    private let onSwitchToReceive: ((String, SendSelectionSnapshot) -> Void)?
    private let onExternalActivityChanged: ((Bool) -> Void)?
    #if os(iOS)
    @State private var isFolderPickerPresented = false
    @State private var isPhotoPickerPresented = false
    @State private var externalActivityLeaseHeld = false
    @State private var photoImporter: PhotoDraftImporter?
    @State private var photoImportItemNumber = 0
    @State private var photoImportItemCount = 0
    #endif

    init(
        viewModel: TransferViewModel,
        initialMode: PairingMode = .room,
        initialFiles: [URL] = [],
        initialFileAccess: AnyObject? = nil,
        initialPendingSelectionID: UUID? = nil,
        initialPairingInput: String? = nil,
        nearbySelection: NearbyPairingSelection? = nil,
        nearbyInviteOffer: NearbyInviteOffer? = nil,
        roomControlOffer: ((
            RoomControlTransferOffer,
            @escaping (Bool) -> Void
        ) -> Void)? = nil,
        roomControlEndpoint: RoomControlEndpoint? = nil,
        rememberedRoomRelationshipID: String? = nil,
        onRoomOfferPendingChange: ((Bool) -> Void)? = nil,
        onRememberedRoomQueued: (() -> Void)? = nil,
        onInitialPairingInputConsumed: (() -> Void)? = nil,
        onSwitchToReceive: ((String, SendSelectionSnapshot) -> Void)? = nil,
        onExternalActivityChanged: ((Bool) -> Void)? = nil
    ) {
        self.viewModel = viewModel
        self.initialPairingInput = initialPairingInput
        self.nearbySelection = nearbySelection
        self.nearbyInviteOffer = nearbyInviteOffer
        self.roomControlOffer = roomControlOffer
        self.roomControlEndpoint = roomControlEndpoint
        self.rememberedRoomRelationshipID = rememberedRoomRelationshipID
        self.onRoomOfferPendingChange = onRoomOfferPendingChange
        self.onRememberedRoomQueued = onRememberedRoomQueued
        self.onInitialPairingInputConsumed = onInitialPairingInputConsumed
        self.onSwitchToReceive = onSwitchToReceive
        self.onExternalActivityChanged = onExternalActivityChanged
        _mode = State(initialValue: initialMode)
        _selectedItems = State(initialValue: initialFiles)
        _filePathInput = State(initialValue: initialFiles.count == 1 ? initialFiles[0].path : "")
        _selectedSourceAccess = State(initialValue: initialFileAccess)
        _selectedPendingSelectionID = State(initialValue: initialPendingSelectionID)
    }

    var body: some View {
        #if os(iOS)
        VStack(spacing: 0) {
            scrollContent
        }
        .safeAreaInset(edge: .bottom) {
            if !browserShareOnly { bottomActionBar }
        }
        .sheet(isPresented: $isQRScannerPresented) {
            QRCodeScannerSheet(language: uiLanguage) { value in
                handleScannedInvite(value)
            }
        }
        .sheet(isPresented: $isFileImporterPresented) {
            FilePickerSheet(
                initialDirectoryURL: filePickerInitialDirectoryURL,
                onPick: { urls in
                    setExternalActivityActive(false)
                    isFileImporterPresented = false
                    handleImportedItems(.success(urls))
                },
                onCancel: {
                    setExternalActivityActive(false)
                    isFileImporterPresented = false
                }
            )
            .accessibilityIdentifier("send_file_picker_sheet")
        }
        .sheet(isPresented: $isFolderPickerPresented) {
            MultiFolderPickerSheet(
                initialDirectoryURL: folderPickerInitialDirectoryURL,
                onPick: { urls in
                    setExternalActivityActive(false)
                    isFolderPickerPresented = false
                    handleImportedFolders(urls)
                },
                onCancel: {
                    setExternalActivityActive(false)
                    isFolderPickerPresented = false
                }
            )
            .accessibilityIdentifier("send_folder_picker_sheet")
        }
        .sheet(isPresented: $isPhotoPickerPresented) {
            PhotoPickerSheet(
                onPick: { providers in
                    setExternalActivityActive(false)
                    isPhotoPickerPresented = false
                    beginPhotoImport(providers)
                },
                onCancel: {
                    setExternalActivityActive(false)
                    isPhotoPickerPresented = false
                }
            )
            .accessibilityIdentifier("send_photo_picker_sheet")
        }
        .onAppear(perform: adoptSharedSelectionIfAvailable)
        .onAppear(perform: applyInitialPairingInputIfNeeded)
        .onAppear(perform: prepareCurrentSelectionIfNeeded)
        .onChange(of: model.pendingSendSelection?.id) { _ in
            adoptSharedSelectionIfAvailable()
        }
        .onChange(of: viewModel.preparedManifestSourcePaths) { paths in
            adoptPreparedManifestPaths(paths)
        }
        .onDisappear {
            setExternalActivityActive(false)
            cancelPhotoImport()
            cancelNearbyInviteDelivery()
        }
        #else
        VStack(spacing: 0) {
            scrollContent
            if !browserShareOnly {
                footerMessage
                primaryButton
                    .padding(.top, 12)
            }
        }
        .onAppear(perform: adoptSharedSelectionIfAvailable)
        .onAppear(perform: applyInitialPairingInputIfNeeded)
        .onAppear(perform: prepareCurrentSelectionIfNeeded)
        .onChange(of: model.pendingSendSelection?.id) { _ in
            adoptSharedSelectionIfAvailable()
        }
        .onChange(of: viewModel.preparedManifestSourcePaths) { paths in
            adoptPreparedManifestPaths(paths)
        }
        #endif
    }

    private var scrollContent: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                #if os(iOS)
                if let nearbySelection {
                    NearbyTransferContextView(
                        selection: nearbySelection,
                        deliversInvitationOnStart: nearbyInviteOffer != nil,
                        isDelivering: nearbyInviteDelivery.isDelivering,
                        error: nearbyInviteDelivery.error
                    )
                }
                #endif
                if !browserShare.isActive {
                    fileSection
                } else if let summary = viewModel.preparedInventorySummary {
                    Text(preparedInventorySummaryText(summary))
                        .font(.footnote.monospacedDigit())
                        .foregroundStyle(Theme.muted)
                }
                if browserShareOnly {
                    BrowserSharePanel(
                        session: browserShare,
                        draft: viewModel,
                        isImporting: isPhotoImporting
                    )
                } else {
                    if roomControlOffer == nil && rememberedRoomRelationshipID == nil {
                        connectionSection
                    }
                    #if os(iOS)
                    if SendSelectionPresentationPolicy.showsTransferStatus(
                        hasTransferActivity: viewModel.transferActivity != nil
                    ) {
                        TransferStatusView(viewModel: viewModel)
                    }
                    #else
                    TransferStatusView(viewModel: viewModel)
                    #endif
                }
            }
            .padding(.vertical, 12)
            #if os(iOS)
            .padding(.bottom, Self.mobileScrollBottomClearance)
            #endif
        }
        .accessibilityIdentifier("send_content_scroll")
        .onAppear { refreshPairingInviteIfNeeded() }
        .onDisappear {
            guard browserShareOnly else { return }
            browserShare.stop()
            #if os(iOS)
            guard !externalActivityLeaseHeld else { return }
            #endif
            viewModel.cancelManifestPreparation()
            try? (selectedSourceAccess as? ShareDraftLease)?.discard()
        }
        .onChange(of: mode) { newMode in
            if newMode == .room {
                refreshPairingInviteIfNeeded()
            }
        }
        .onChange(of: serverURL) { _ in refreshPairingInviteForSettingsChange() }
        .onChange(of: relayURL) { _ in refreshPairingInviteForSettingsChange() }
        .onChange(of: viewModel.isBusy) { isBusy in
            if isBusy {
                invite = ""
                pairingInvite = nil
                roomQRCodeImage = nil
                roomQRCodePayload = ""
            }
        }
    }

    @ViewBuilder private var connectionSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            #if os(macOS)
            if !rememberedPeers.isEmpty {
                rememberedPeerSection
            }
            #endif
            if mode == .invite {
                inviteSection
            } else if mode == .room {
                roomModeSection
            } else if mode == .remembered {
                EmptyView()
            } else {
                TokenField(token: $token, disabled: viewModel.isBusy)
                    .card(padding: 14)
            }
            if mode == .room || mode == .invite {
                rememberConsentSection
            }
        }
    }

    #if os(macOS)
    private var rememberedPeerSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            Text(AppText.localized(
                "transfer.pairing.remembered_devices",
                language: uiLanguage
            ))
                .font(.headline.weight(.semibold))
            ForEach(rememberedPeers) { peer in
                HStack {
                    Button {
                        selectedRememberedPeer = peer
                        mode = .remembered
                    } label: {
                        Label(peer.label, systemImage: selectedRememberedPeer?.id == peer.id
                            ? "checkmark.circle.fill"
                            : "laptopcomputer.and.iphone")
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .buttonStyle(.plain)
                    .disabled(viewModel.isBusy)
                    Button(role: .destructive) {
                        try? RememberedPeerStore.shared.delete(peer)
                        refreshRememberedPeers()
                    } label: {
                        Image(systemName: "trash")
                    }
                    .disabled(viewModel.isBusy)
                    .accessibilityLabel(AppText.localized(
                        "transfer.pairing.forget_device",
                        language: uiLanguage
                    ))
                }
            }
        }
        .card(padding: 14)
    }
    #endif

    private var rememberConsentSection: some View {
        VStack(alignment: .leading, spacing: 8) {
            Toggle(
                AppText.localized("transfer.pairing.remember_device", language: uiLanguage),
                isOn: $rememberAfterPairing
            )
            .disabled(viewModel.isBusy)
            if rememberAfterPairing {
                TextField(
                    AppText.localized("transfer.pairing.device_label", language: uiLanguage),
                    text: $rememberLabel
                )
                .textFieldStyle(.roundedBorder)
                .disabled(viewModel.isBusy)
            }
        }
        .card(padding: 14)
    }

    @ViewBuilder private var roomModeSection: some View {
        #if os(iOS)
        VStack(alignment: .leading, spacing: 14) {
            PairingPanelSelector(selection: $pairingPanel, disabled: viewModel.isBusy)
            Text(TransferPairingText.guidance(direction: .send, language: uiLanguage))
            .font(.footnote)
            .foregroundStyle(Theme.muted)
            .fixedSize(horizontal: false, vertical: true)
            .accessibilityIdentifier("send_pairing_guidance")

            Group {
                if pairingPanel == .scan {
                    VStack(spacing: 14) {
                        Image(systemName: "qrcode.viewfinder")
                            .font(.system(size: 48, weight: .medium))
                            .foregroundStyle(Theme.accentStrong)
                        Text(TransferPairingText.scanPrompt(
                            direction: .send,
                            language: uiLanguage
                        ))
                            .font(.headline.weight(.semibold))
                            .foregroundStyle(Theme.text)
                        Button {
                            isQRScannerPresented = true
                        } label: {
                            Label(
                                AppText.localized(
                                    "transfer.pairing.open_scanner",
                                    language: uiLanguage
                                ),
                                systemImage: "camera"
                            )
                                .frame(maxWidth: .infinity, minHeight: 48)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(Theme.accent)
                        .accessibilityIdentifier("send_scan_receiver_qr")
                    }
                    .frame(maxWidth: .infinity, minHeight: 230)
                } else if !invite.trimmed.isEmpty {
                    VStack(spacing: 12) {
                        Image(systemName: "checkmark.circle.fill")
                            .font(.system(size: 42))
                            .foregroundStyle(Theme.success)
                        Text(AppText.localized(
                            "transfer.pairing.link_ready",
                            language: uiLanguage
                        ))
                            .font(.headline.weight(.semibold))
                            .foregroundStyle(Theme.text)
                        Button(AppText.localized(
                            "transfer.pairing.clear_show_qr",
                            language: uiLanguage
                        )) {
                            invite = ""
                        }
                        .buttonStyle(.bordered)
                    }
                    .frame(maxWidth: .infinity, minHeight: 230)
                } else {
                    VStack(spacing: 12) {
                        if let image = roomQRCodeImage {
                            QRCard(image: image, size: 184)
                                .accessibilityLabel(TransferPairingText.qrAccessibility(
                                    direction: .send,
                                    language: uiLanguage
                                ))
                                .accessibilityIdentifier("send_room_qr")
                        } else {
                            qrPlaceholder
                        }
                        Button {
                            copyWithToast(
                                pairingInvite?.payload ?? "",
                                AppText.localized(
                                    "transfer.pairing.link_copied",
                                    language: uiLanguage
                                ),
                                language: uiLanguage
                            )
                        } label: {
                            Label(
                                AppText.localized(
                                    "transfer.pairing.copy_link",
                                    language: uiLanguage
                                ),
                                systemImage: "doc.on.doc"
                            )
                            .frame(maxWidth: .infinity, minHeight: 40)
                        }
                        .buttonStyle(.bordered)
                        .disabled(pairingInvite == nil)
                        .accessibilityIdentifier("send_invite_copy")
                    }
                    .frame(maxWidth: .infinity, minHeight: 230)
                }
            }

            RoomCodeField(
                code: inviteBinding,
                disabled: viewModel.isBusy,
                title: AppText.localized(
                    "transfer.pairing.enter_complete_link",
                    language: uiLanguage
                ),
                placeholder: "envoix://invite/v2/…",
                pasteAction: pastePairingInput,
                helper: "",
                accessibilityIdentifier: "send_invite_input"
            )
        }
        .card(raised: true, padding: 18)
        #else
        VStack(alignment: .center, spacing: 16) {
            VStack(spacing: 4) {
                Text(AppText.localized(
                    "transfer.pairing.share_title",
                    language: uiLanguage
                ))
                    .font(.title2.weight(.semibold))
                    .foregroundStyle(Theme.text)
                Text(TransferPairingText.desktopDetail(
                    direction: .send,
                    language: uiLanguage
                ))
                .font(.body)
                .foregroundStyle(Theme.muted)
                .multilineTextAlignment(.center)
            }

            if let image = roomQRCodeImage {
                QRCard(image: image, size: 208)
                    .accessibilityLabel(TransferPairingText.qrAccessibility(
                        direction: .send,
                        language: uiLanguage
                    ))
                    .accessibilityIdentifier("send_room_qr")
            } else {
                qrPlaceholder
            }

            HStack(spacing: 8) {
                Button {
                    copyWithToast(
                        pairingInvite?.payload ?? "",
                        AppText.localized(
                            "transfer.pairing.link_copied",
                            language: uiLanguage
                        ),
                        language: uiLanguage
                    )
                } label: {
                    Label(
                        AppText.localized("transfer.pairing.copy_link", language: uiLanguage),
                        systemImage: "doc.on.doc"
                    )
                        .frame(minHeight: 34)
                        .contentShape(Rectangle())
                }
                .disabled(pairingInvite == nil)

                Button {
                    invite = ""
                    refreshPairingInvite()
                } label: {
                    Label(
                        AppText.localized("common.new", language: uiLanguage),
                        systemImage: "arrow.clockwise"
                    )
                        .frame(minHeight: 34)
                        .contentShape(Rectangle())
                }
                .disabled(viewModel.isBusy)
            }
            .buttonStyle(.bordered)

            RoomCodeField(
                code: inviteBinding,
                disabled: viewModel.isBusy,
                title: TransferPairingText.joinOtherTitle(
                    direction: .send,
                    language: uiLanguage
                ),
                placeholder: "envoix://invite/v2/…",
                helper: AppText.localized(
                    "transfer.pairing.send.join_receiver_helper",
                    language: uiLanguage
                ),
                accessibilityIdentifier: "send_invite_input"
            )

            HStack(spacing: 8) {
                Button {
                    pastePairingInput()
                } label: {
                    Label(
                        AppText.localized("common.paste", language: uiLanguage),
                        systemImage: "doc.on.clipboard"
                    )
                        .frame(minHeight: 34)
                        .contentShape(Rectangle())
                }
                .disabled(viewModel.isBusy)

                #if os(iOS)
                Button {
                    isQRScannerPresented = true
                } label: {
                    Label(
                        TransferPairingText.scanAction(
                            direction: .send,
                            language: uiLanguage
                        ),
                        systemImage: "qrcode.viewfinder"
                    )
                        .frame(minHeight: 34)
                        .contentShape(Rectangle())
                }
                .disabled(viewModel.isBusy)
                #endif
            }
            .buttonStyle(.bordered)
            .controlSize(.small)
        }
        .card(raised: true, padding: 18)
        #endif
    }

    private var inviteBinding: Binding<String> {
        Binding(
            get: { invite },
            set: { value in invite = value }
        )
    }

    @ViewBuilder private var footerMessage: some View {
        if concurrencyBlocked {
            Text(AppText.localized(
                "send.concurrent.finish_receive",
                language: uiLanguage
            ))
                .font(.callout)
                .foregroundStyle(Theme.muted)
                .padding(.bottom, 8)
        }
    }

    private var primaryButton: some View {
        Button(action: primaryButtonAction) {
            Label(
                primaryLabel,
                systemImage: viewModel.isPreparingManifest
                    ? "xmark"
                    : (viewModel.isBusy
                        ? "list.bullet.rectangle"
                        : ((nearbyInviteDelivery.isDelivering
                            || pendingRoomOfferID != nil
                            || isQueueingRememberedRoom)
                            ? "dot.radiowaves.left.and.right"
                            : "paperplane"))
            )
                .frame(maxWidth: .infinity, minHeight: 44)
                .contentShape(Rectangle())
        }
        .keyboardShortcut(.defaultAction)
        .buttonStyle(PrimaryActionButtonStyle())
        .disabled(
            !viewModel.isPreparingManifest
                && (viewModel.isBusy
                    || viewModel.isFinalizing
                    || nearbyInviteDelivery.isDelivering
                    || pendingRoomOfferID != nil
                    || isQueueingRememberedRoom
                    || isPhotoImporting
                    || !canSend
                    || concurrencyBlocked)
        )
        .accessibilityIdentifier("send_start_button")
    }

    #if os(iOS)
    private var bottomActionBar: some View {
        Group {
            if viewModel.isPreparingManifest || !viewModel.isBusy {
                VStack(spacing: 8) {
                    footerMessage
                    primaryButton
                }
                .padding(.horizontal, 16)
                .padding(.top, 10)
                .padding(.bottom, 8)
                .background(.regularMaterial)
            }
        }
    }
    #endif

    private var fileSection: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text(AppText.localized("send.selection.title", language: uiLanguage))
                .font(.headline.weight(.semibold))
                .foregroundStyle(Theme.text)
            #if os(iOS)
            selectionSourceActions

            if isPhotoImporting {
                HStack(spacing: 10) {
                    ProgressView()
                        .controlSize(.small)
                    Text(SendPresentationText.photoImportProgress(
                        itemNumber: photoImportItemNumber,
                        itemCount: photoImportItemCount,
                        language: uiLanguage
                    ))
                    .font(.footnote)
                    .foregroundStyle(Theme.muted)
                    .fixedSize(horizontal: false, vertical: true)
                }
                .accessibilityIdentifier("send_photo_import_progress")
            }

            if !selectedItems.isEmpty,
               viewModel.preparedInventoryRoots.isEmpty {
                fileChooserLabel
                    .accessibilityElement(children: .combine)
                    .accessibilityIdentifier("send_selection_summary")
                    .accessibilityValue(String(selectedItems.count))
            }

            preparationState
            preparedItems
            #else
            Button {
                let urls = chooseSendItems()
                if !urls.isEmpty { selectItems(urls) }
            } label: {
                fileChooserLabel
            }
            .buttonStyle(.plain)
            .disabled(viewModel.isBusy)
            .accessibilityIdentifier("send_file_picker")
            .accessibilityValue(String(selectedItems.count))
            Button(action: pasteClipboardSelection) {
                Label(
                    AppText.localized("send.selection.clipboard_action", language: uiLanguage),
                    systemImage: "doc.on.clipboard"
                )
                .frame(maxWidth: .infinity, minHeight: 36)
            }
            .buttonStyle(.bordered)
            .disabled(selectionMutationDisabled)
            .accessibilityIdentifier("send_clipboard_paste")
            preparationState
            preparedItems
            #endif

            Text(selectionGuidance)
            .font(.caption)
            .foregroundStyle(Theme.muted)
            .accessibilityIdentifier("send_selection_limit")

            #if os(macOS)
            filePathTools
            #endif
        }
        .padding(18)
        .frame(maxWidth: .infinity)
        .background(dropTargeted ? Theme.accentSoft : Theme.surface)
        .overlay(
            RoundedRectangle(cornerRadius: Theme.cardRadius)
                .strokeBorder(
                    dropTargeted ? Theme.accent : Theme.accent.opacity(0.45),
                    style: StrokeStyle(lineWidth: dropTargeted ? 2 : 1.2, dash: [8])
                )
        )
        .clipShape(RoundedRectangle(cornerRadius: Theme.cardRadius))
        .onDrop(of: [.fileURL], isTargeted: $dropTargeted) { providers in
            guard !viewModel.isBusy else { return false }
            loadDroppedItems(providers)
            return true
        }
    }

    @ViewBuilder private var preparationState: some View {
        if viewModel.isPreparingManifest {
            HStack(spacing: 10) {
                ProgressView()
                    .controlSize(.small)
                Text(AppText.localized(
                    "send.selection.preparing",
                    language: uiLanguage
                ))
                .font(.footnote)
                .foregroundStyle(Theme.muted)
            }
            .accessibilityIdentifier("send_selection_preparing")
        } else if viewModel.transferActivity == nil,
                  viewModel.presentationState == .failed,
                  !viewModel.statusText.isEmpty {
            Label(viewModel.statusText, systemImage: "exclamationmark.triangle.fill")
                .font(.footnote)
                .foregroundStyle(Theme.danger)
                .fixedSize(horizontal: false, vertical: true)
                .accessibilityIdentifier("send_selection_error")
        }
    }

    @ViewBuilder private var preparedItems: some View {
        if let summary = viewModel.preparedInventorySummary,
           !viewModel.preparedInventoryRoots.isEmpty {
            VStack(alignment: .leading, spacing: 6) {
                Text(preparedInventorySummaryText(summary))
                    .font(.footnote.monospacedDigit())
                    .foregroundStyle(Theme.muted)
                ForEach(viewModel.preparedInventoryRoots.prefix(6), id: \.itemId) { item in
                    HStack(spacing: 6) {
                        Image(systemName: sendInventoryIcon(
                            name: item.name,
                            isDirectory: item.kind == .directory
                        ))
                        .foregroundStyle(item.kind == .directory ? Theme.warning : Theme.accentStrong)
                        .frame(width: 24)
                        Text(item.name)
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Spacer(minLength: 8)
                        if item.kind == .file {
                            Text(byteString(item.plaintextSize))
                                .monospacedDigit()
                        }
                        Button(role: .destructive) {
                            viewModel.removeManifestSource(rootItemID: item.rootItemId)
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .font(.body.weight(.semibold))
                                .frame(width: 32, height: 32)
                        }
                        .buttonStyle(.plain)
                        .foregroundStyle(Theme.danger)
                        .disabled(viewModel.isPreparingManifest || viewModel.isBusy)
                        .accessibilityLabel(SendPresentationText.removeItem(
                            item.name,
                            language: uiLanguage
                        ))
                        .accessibilityIdentifier("remove_prepared_source_\(item.rootItemId)")
                    }
                    .font(.footnote)
                    .foregroundStyle(item.hasWarning ? Theme.danger : Theme.muted)
                    .padding(.horizontal, 9)
                    .frame(minHeight: 34)
                    .background(Theme.surfaceRaised, in: RoundedRectangle(cornerRadius: 9))
                }
                if summary.rootCount > 6 {
                    Text(SendPresentationText.additionalTopLevelItems(
                        Int(summary.rootCount - 6),
                        language: uiLanguage
                    ))
                    .font(.footnote)
                    .foregroundStyle(Theme.muted)
                }
                sourceAccessDecisions
            }
            .accessibilityIdentifier("prepared_inventory")
        }
    }

    @ViewBuilder private var sourceAccessDecisions: some View {
        if !viewModel.pendingSourceSelections.isEmpty {
            Divider().overlay(Theme.line)
            VStack(alignment: .leading, spacing: 10) {
                Text(AppText.localized(
                    "send.selection.source_access.title",
                    language: uiLanguage
                ))
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(Theme.text)
                ForEach(viewModel.pendingSourceSelections, id: \.rootItemId) { selection in
                    VStack(alignment: .leading, spacing: 7) {
                        Text(selection.requestedName)
                            .font(.body.weight(.semibold))
                            .lineLimit(1)
                            .truncationMode(.middle)
                        Text(AppText.localized(
                            "send.selection.source_access.detail",
                            language: uiLanguage
                        ))
                        .font(.footnote)
                        .foregroundStyle(Theme.muted)
                        .fixedSize(horizontal: false, vertical: true)
                        HStack {
                            Button(AppText.localized(
                                "send.selection.source_access.approve",
                                language: uiLanguage
                            )) {
                                viewModel.approvePartialManifestSource(rootItemID: selection.rootItemId)
                            }
                            .buttonStyle(.borderedProminent)
                            Button(AppText.localized("common.remove", language: uiLanguage)) {
                                viewModel.removeManifestSource(rootItemID: selection.rootItemId)
                            }
                            .buttonStyle(.bordered)
                            .accessibilityLabel(SendPresentationText.removeItem(
                                selection.requestedName,
                                language: uiLanguage
                            ))
                        }
                    }
                }
            }
        }
    }

    private func preparedInventorySummaryText(_ summary: FfiInventorySummaryV2) -> String {
        SendPresentationText.inventorySummary(
            rootCount: summary.rootCount,
            fileCount: summary.fileCount,
            folderCount: summary.directoryCount,
            warningCount: summary.warningCount,
            byteDescription: byteString(summary.totalPlaintextBytes),
            language: uiLanguage
        )
    }

    private func sendInventoryIcon(name: String, isDirectory: Bool) -> String {
        if isDirectory { return "folder.fill" }
        switch URL(fileURLWithPath: name).pathExtension.lowercased() {
        case "jpg", "jpeg", "png", "gif", "heic", "webp": return "photo"
        case "mov", "mp4", "m4v": return "video"
        case "mp3", "m4a", "wav", "flac": return "waveform"
        case "pdf": return "doc.richtext"
        case "zip", "tar", "gz", "7z": return "archivebox"
        default: return "doc.fill"
        }
    }

    private var selectionGuidance: String {
        #if os(iOS)
        SendPresentationText.guidance(
            platform: .mobile,
            language: uiLanguage
        )
        #else
        SendPresentationText.guidance(
            platform: .desktop,
            language: uiLanguage
        )
        #endif
    }

    #if os(iOS)
    private var filePickerInitialDirectoryURL: URL? {
        #if DEBUG
        guard ProcessInfo.processInfo.arguments.contains("--ui-testing-file-picker") else {
            return nil
        }
        return FilePickerUITestFixture.initialDirectoryURL()
        #else
        return nil
        #endif
    }

    private var folderPickerInitialDirectoryURL: URL? {
        #if DEBUG
        guard ProcessInfo.processInfo.arguments.contains("--ui-testing-folder-picker") else {
            return nil
        }
        return FolderPickerUITestFixture.initialDirectoryURL()
        #else
        return nil
        #endif
    }

    private var selectionSourceActions: some View {
        HStack(spacing: 10) {
            selectionSourceAction(
                AppText.localized("send.selection.source.photos", language: uiLanguage),
                systemImage: "photo.on.rectangle",
                identifier: "send_photo_picker"
            ) {
                setExternalActivityActive(true)
                isPhotoPickerPresented = true
            }
            selectionSourceAction(
                AppText.localized("send.selection.source.files", language: uiLanguage),
                systemImage: "doc.badge.plus",
                identifier: "send_file_picker"
            ) {
                setExternalActivityActive(true)
                isFileImporterPresented = true
            }
            selectionSourceAction(
                AppText.localized("send.selection.source.folder", language: uiLanguage),
                systemImage: "folder.badge.plus",
                identifier: "send_folder_picker"
            ) {
                setExternalActivityActive(true)
                isFolderPickerPresented = true
            }
        }
    }

    #if os(iOS)
    private func setExternalActivityActive(_ active: Bool) {
        guard externalActivityLeaseHeld != active else { return }
        externalActivityLeaseHeld = active
        onExternalActivityChanged?(active)
    }
    #endif

    private func selectionSourceAction(
        _ title: String,
        systemImage: String,
        identifier: String,
        action: @escaping () -> Void
    ) -> some View {
        Button(action: action) {
            VStack(spacing: 8) {
                Image(systemName: systemImage)
                    .font(.title3.weight(.semibold))
                Text(title)
                    .font(.subheadline.weight(.semibold))
                    .multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .foregroundStyle(Theme.accentStrong)
            .frame(maxWidth: .infinity, minHeight: 72)
            .background(Theme.accentSoft.opacity(0.65), in: RoundedRectangle(cornerRadius: Theme.cardRadius))
            .contentShape(RoundedRectangle(cornerRadius: Theme.cardRadius))
        }
        .buttonStyle(.plain)
        .disabled(selectionMutationDisabled)
        .accessibilityIdentifier(identifier)
    }
    #endif

    @ViewBuilder private var fileChooserLabel: some View {
        #if os(iOS)
        HStack(spacing: 12) {
            Image(systemName: selectionIcon)
                .font(.system(size: 28, weight: .semibold))
                .foregroundStyle(Theme.accentStrong)
                .frame(width: 38, height: 38)
                .background(Theme.accentSoft, in: RoundedRectangle(cornerRadius: Theme.cardRadius))

            VStack(alignment: .leading, spacing: 4) {
                Text(selectionTitle)
                    .font(.headline.weight(.semibold))
                    .foregroundStyle(selectedItems.isEmpty ? Theme.text : Theme.accentStrong)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Text(selectionSubtitle)
                    .font(.footnote)
                    .foregroundStyle(Theme.muted)
                    .fixedSize(horizontal: false, vertical: true)
            }

            Spacer(minLength: 8)
            Image(systemName: "checkmark.circle.fill")
                .font(.body.weight(.semibold))
                .foregroundStyle(Theme.success)
        }
        .frame(maxWidth: .infinity, minHeight: 76, alignment: .leading)
        .contentShape(RoundedRectangle(cornerRadius: Theme.cardRadius))
        #else
        VStack(spacing: 10) {
            Image(systemName: selectionIcon)
                .font(.system(size: 48, weight: .semibold))
                .foregroundStyle(Theme.accentStrong)

            Text(selectionTitle)
                .font(.title2.weight(.semibold))
                .foregroundStyle(selectedItems.isEmpty ? Theme.text : Theme.accentStrong)
                .lineLimit(1)
                .truncationMode(.middle)

            Text(selectionSubtitle)
                .font(.body)
                .foregroundStyle(Theme.muted)
                .multilineTextAlignment(.center)
                .lineLimit(2)
        }
        .frame(maxWidth: .infinity, minHeight: 150)
        .contentShape(RoundedRectangle(cornerRadius: Theme.cardRadius))
        #endif
    }

    private var filePathTools: some View {
        HStack(spacing: 8) {
            Image(systemName: "link")
                .font(.callout.weight(.semibold))
                .foregroundStyle(Theme.muted)

            TextField(
                AppText.localized("send.path.placeholder", language: uiLanguage),
                text: $filePathInput
            )
                .textFieldStyle(.plain)
                .font(.callout.monospaced())
                .foregroundStyle(Theme.text)
                .onSubmit(applyPathInput)
                .disabled(viewModel.isBusy)

            Button(action: applyPathInput) {
                Label(
                    AppText.localized("send.path.use", language: uiLanguage),
                    systemImage: "checkmark"
                )
                    .labelStyle(.iconOnly)
                    .frame(width: 28, height: 28)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .foregroundStyle(filePathInput.trimmed.isEmpty ? Theme.muted : Theme.accentStrong)
            .disabled(viewModel.isBusy || filePathInput.trimmed.isEmpty)
            .help(AppText.localized("send.path.use_help", language: uiLanguage))

            Button {
                let paths = selectedItems.map(\.path).joined(separator: "\n")
                copyWithToast(
                    paths,
                    AppText.localized("send.path.copied", language: uiLanguage),
                    language: uiLanguage
                )
            } label: {
                Label(
                    AppText.localized("send.path.copy", language: uiLanguage),
                    systemImage: "doc.on.doc"
                )
                    .labelStyle(.iconOnly)
                    .frame(width: 28, height: 28)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .foregroundStyle(selectedItems.isEmpty ? Theme.muted : Theme.accentStrong)
            .disabled(selectedItems.isEmpty)
            .help(AppText.localized("send.path.copy_help", language: uiLanguage))
        }
        .padding(.horizontal, 10)
        .frame(minHeight: 44)
        .background(Theme.surface)
        .overlay(
            RoundedRectangle(cornerRadius: Theme.cardRadius)
                .strokeBorder(Theme.line.opacity(0.75), lineWidth: 0.8)
        )
        .clipShape(RoundedRectangle(cornerRadius: Theme.cardRadius))
    }

    private var inviteSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            VStack(alignment: .leading, spacing: 3) {
                Text(AppText.localized("send.invite.receiver_link_title", language: uiLanguage))
                    .font(.title3.weight(.semibold))
                    .foregroundStyle(Theme.text)
                Text(AppText.localized(
                    "send.invite.receiver_link_detail",
                    language: uiLanguage
                ))
                    .font(.body)
                    .foregroundStyle(Theme.muted)
            }
            HStack(alignment: .top, spacing: 8) {
                SecureField("envoix://invite/v2/…", text: $invite)
                    .textFieldStyle(.plain)
                    .font(.body.monospaced())
                    .foregroundStyle(Theme.text)
                    .disabled(viewModel.isBusy)
                Button {
                    pastePairingInput()
                } label: {
                    Label(
                        AppText.localized("common.paste", language: uiLanguage),
                        systemImage: "doc.on.clipboard"
                    )
                        .frame(minHeight: 34)
                        .contentShape(Rectangle())
                }
                .disabled(viewModel.isBusy)
                #if os(iOS)
                Button {
                    isQRScannerPresented = true
                } label: {
                    Label(
                        TransferPairingText.scanAction(
                            direction: .send,
                            language: uiLanguage
                        ),
                        systemImage: "qrcode.viewfinder"
                    )
                        .frame(minHeight: 34)
                        .contentShape(Rectangle())
                }
                .disabled(viewModel.isBusy)
                #endif
            }
            .padding(.horizontal, 10)
            .frame(minHeight: 44)
            .background(Theme.surface)
            .overlay(
                RoundedRectangle(cornerRadius: Theme.cardRadius)
                    .strokeBorder(Theme.line.opacity(0.75), lineWidth: 0.8)
            )
            .clipShape(RoundedRectangle(cornerRadius: Theme.cardRadius))
        }
        .card(padding: 14)
    }

    private var qrPlaceholder: some View {
        VStack(spacing: 10) {
            Image(systemName: "qrcode")
                .font(.system(size: 72, weight: .medium))
                .foregroundStyle(Theme.muted)
            Text(AppText.localized("transfer.pairing.qr_placeholder", language: uiLanguage))
                .font(.title3.weight(.semibold))
                .foregroundStyle(Theme.muted)
        }
        .frame(width: 236, height: 236)
        .background(Theme.surface)
        .overlay(
            RoundedRectangle(cornerRadius: Theme.cardRadius)
                .strokeBorder(Theme.line.opacity(0.75), lineWidth: 0.8)
        )
        .clipShape(RoundedRectangle(cornerRadius: Theme.cardRadius))
    }

    private func handleScannedInvite(_ value: String) -> String? {
        applyPairingInput(value, source: .scan)
    }

    private enum PairingInputSource {
        case paste
        case scan
    }

    private func pastePairingInput() {
        guard let value = pasteboardString()?.trimmed, !value.isEmpty else {
            ToastCenter.shared.show(AppText.localized(
                "transfer.pairing.clipboard_empty",
                language: uiLanguage
            ))
            return
        }
        _ = applyPairingInput(value, source: .paste)
    }

    @discardableResult
    private func applyPairingInput(_ value: String, source: PairingInputSource) -> String? {
        let input = value.trimmed
        do {
            guard input.hasPrefix(inviteV2URLPrefix) else {
                throw RuntimeSettingsError(AppText.localized(
                    "transfer.pairing.enter_complete_error",
                    language: uiLanguage
                ))
            }
            _ = try parsePairingInviteForRole(input: input, localRole: .send)
            invite = input
            mode = .invite
            let message = TransferPairingText.inputAccepted(
                scanned: source == .scan,
                language: uiLanguage
            )
            ToastCenter.shared.show(message)
            return nil
        } catch {
            let message = AppText.localized(
                "transfer.pairing.invalid_link",
                language: uiLanguage
            )
            ToastCenter.shared.show(message)
            return message
        }
    }

    private func applyInitialPairingInputIfNeeded() {
        guard !didApplyInitialPairingInput,
              let initialPairingInput,
              !initialPairingInput.trimmed.isEmpty else { return }
        didApplyInitialPairingInput = true
        _ = applyPairingInput(initialPairingInput, source: .scan)
        onInitialPairingInputConsumed?()
    }

    private func refreshPairingInviteIfNeeded() {
        guard !browserShareOnly,
              roomControlOffer == nil,
              rememberedRoomRelationshipID == nil,
              mode == .room,
              pairingInvite == nil else {
            return
        }
        refreshPairingInvite()
    }

    private func refreshPairingInviteForSettingsChange() {
        guard !browserShareOnly,
              roomControlOffer == nil,
              rememberedRoomRelationshipID == nil,
              mode == .room,
              !viewModel.isBusy else {
            return
        }
        refreshPairingInvite()
    }

    private func refreshPairingInvite() {
        do {
            let invite = try makePairingInvite(role: .send, broker: serverURL, relay: relayURL)
            pairingInvite = invite
            updateRoomQRCode(for: invite.payload)
        } catch {
            viewModel.handleFailed(error.localizedDescription)
        }
    }

    private func activeSendPairingInvite() throws -> FfiPairingInvite {
        if let invite = pairingInvite {
            let code = invite.roomCode.trimmed
            if !code.isEmpty {
                updateRoomQRCode(for: invite.payload)
                return invite
            }
        }
        let invite = try makePairingInvite(role: .send, broker: serverURL, relay: relayURL)
        pairingInvite = invite
        updateRoomQRCode(for: invite.payload)
        return invite
    }

    private func updateRoomQRCode(for payload: String) {
        guard roomQRCodePayload != payload else { return }
        roomQRCodePayload = payload
        roomQRCodeImage = payload.isEmpty ? nil : QRCode.image(from: payload)
    }

    private func runtimeSettings(for parsed: FfiPairingInvite) throws -> EnvoixRuntimeSettings {
        try RuntimeSettingsProvider.make(
            transferInvitation: parsed,
            concurrentTransfers: concurrentTransfers,
            language: language,
            candidatesAllow: candidatesAllow,
            candidatesDeny: candidatesDeny,
            speedLimit: speedLimit
        )
    }

    private var primaryLabel: String {
        SendPresentationText.primaryAction(
            isPreparingManifest: viewModel.isPreparingManifest,
            isDeliveringInvitation: nearbyInviteDelivery.isDelivering,
            isWaitingForAcceptance: pendingRoomOfferID != nil,
            isAddingToRoom: isQueueingRememberedRoom,
            isBusy: viewModel.isBusy,
            canAddToRoom: rememberedRoomRelationshipID != nil,
            language: uiLanguage
        )
    }

    private var isPhotoImporting: Bool {
        #if os(iOS)
        photoImporter?.isRunning == true
        #else
        false
        #endif
    }

    private var selectionMutationDisabled: Bool {
        browserShare.isActive ||
            viewModel.isBusy ||
            viewModel.isPreparingManifest ||
            isPhotoImporting ||
            isQueueingRememberedRoom ||
            pendingRoomOfferID != nil
    }

    private var canSend: Bool {
        guard !selectedItems.isEmpty,
              viewModel.isManifestSelectionReady,
              viewModel.pendingSourceSelections.isEmpty else { return false }
        if roomControlOffer != nil || rememberedRoomRelationshipID != nil {
            return true
        }
        if rememberAfterPairing,
           (mode == .room || mode == .invite),
           rememberLabel.trimmed.isEmpty {
            return false
        }
        switch mode {
        case .room:
            return !invite.trimmed.isEmpty || pairingInvite != nil
        case .invite:
            return !invite.trimmed.isEmpty
        case .token:
            return token.trimmed.count >= minTokenLength
        case .remembered:
            #if os(macOS)
            return selectedRememberedPeer != nil
            #else
            return false
            #endif
        }
    }

    private var concurrencyBlocked: Bool {
        !concurrentTransfers
            && !viewModel.isBusy
            && (model.receive.isBusy || model.hasExecutingActivity)
    }

    private var invalidSelectionMessage: String {
        AppText.localized("send.selection.error.unsupported_item", language: uiLanguage)
    }

    private var selectionTitle: String {
        SendPresentationText.selectionTitle(
            itemCount: selectedItems.count,
            singleItemName: selectedItems.first?.lastPathComponent,
            language: uiLanguage
        )
    }

    private var selectionSubtitle: String {
        #if os(iOS)
        let platform = SendPresentationPlatform.mobile
        #else
        let platform = SendPresentationPlatform.desktop
        #endif
        return SendPresentationText.selectionSubtitle(
            itemCount: selectedItems.count,
            singleItemIsDirectory: sendSelectionContainsDirectory(selectedItems),
            platform: platform,
            language: uiLanguage
        )
    }

    private var selectionIcon: String {
        guard !selectedItems.isEmpty else {
            #if os(iOS)
            return "doc.badge.plus"
            #else
            return "square.and.arrow.up"
            #endif
        }
        if selectedItems.count > 1 { return "square.stack.3d.up.fill" }
        return sendSelectionContainsDirectory(selectedItems) ? "folder.fill" : "doc.fill"
    }

    @discardableResult
    private func selectItems(
        _ urls: [URL],
        access: AnyObject? = nil,
        pendingSelectionID: UUID? = nil
    ) -> Bool {
        guard !selectionMutationDisabled, !urls.isEmpty else { return false }
        var seenPaths = Set<String>()
        var accepted: [URL] = []
        for url in urls {
            let standardized = url.standardizedFileURL
            guard seenPaths.insert(standardized.path).inserted else { continue }
            guard let values = try? standardized.resourceValues(
                forKeys: [.isRegularFileKey, .isDirectoryKey, .isSymbolicLinkKey]
            ),
                values.isSymbolicLink != true,
                values.isRegularFile == true || values.isDirectory == true else {
                ToastCenter.shared.show(invalidSelectionMessage)
                return false
            }
            accepted.append(standardized)
        }
        guard !accepted.isEmpty else { return false }
        let supersededDraftID = viewModel.preparedShareDraftID
        let supersededDraft = selectedSourceAccess as? ShareDraftLease
        selectedSourceAccess = access
        selectedPendingSelectionID = pendingSelectionID
        selectedItems = accepted
        filePathInput = accepted.count == 1 ? accepted[0].path : ""
        viewModel.prepareManifestSelection(
            selectedPaths: accepted.map(\.path),
            sourceAccess: access
        )
        if let supersededDraftID,
           supersededDraft?.id == supersededDraftID,
           supersededDraftID != (access as? ShareDraftLease)?.id {
            try? supersededDraft?.discard()
        }
        return true
    }

    private func prepareCurrentSelectionIfNeeded() {
        guard !selectionMutationDisabled else { return }
        if selectedItems.isEmpty, !viewModel.preparedManifestSourcePaths.isEmpty {
            adoptPreparedManifestPaths(viewModel.preparedManifestSourcePaths)
            return
        }
        guard !selectedItems.isEmpty else { return }
        viewModel.prepareManifestSelection(
            selectedPaths: selectedItems.map(\.path),
            sourceAccess: selectedSourceAccess
        )
    }

    private func adoptPreparedManifestPaths(_ paths: [String]) {
        guard !viewModel.isBusy else { return }
        selectedItems = paths.map { URL(fileURLWithPath: $0).standardizedFileURL }
        filePathInput = selectedItems.count == 1 ? selectedItems[0].path : ""
    }

    #if os(iOS)
    private func handleImportedFolders(_ urls: [URL]) {
        do {
            guard !urls.isEmpty else { return }
            guard try adoptUserSelectedItems(urls, expectedKind: .folders) else { return }
            ToastCenter.shared.show(
                SendPresentationText.folderImportReady(
                    count: urls.count,
                    language: uiLanguage
                )
            )
        } catch {
            ToastCenter.shared.show(error.localizedDescription)
        }
    }

    private func beginPhotoImport(_ providers: [NSItemProvider]) {
        guard !providers.isEmpty else { return }
        guard providers.count <= ShareDraftStore.maxItemCount else {
            ToastCenter.shared.show(
                SendPresentationText.photoSelectionLimit(
                    maximum: ShareDraftStore.maxItemCount,
                    language: uiLanguage
                )
            )
            return
        }

        do {
            let store = try viewModel.photoDraftStore()
            let importer = PhotoDraftImporter(store: store)
            photoImporter = importer
            try importer.start(
                providers: providers,
                onProgress: { itemNumber, itemCount in
                    photoImportItemNumber = itemNumber
                    photoImportItemCount = itemCount
                },
                completion: finishPhotoImport
            )
        } catch let error as ShareProviderSelectionError {
            photoImporter = nil
            ToastCenter.shared.show(
                SendPresentationText.photoSelectionError(error, language: uiLanguage)
            )
        } catch {
            photoImporter = nil
            ToastCenter.shared.show(error.localizedDescription)
        }
    }

    private func finishPhotoImport(_ result: Result<PhotoDraftImporter.ImportedDraft, Error>) {
        photoImporter = nil
        photoImportItemNumber = 0
        photoImportItemCount = 0
        switch result {
        case .success(let imported):
            let draft = imported.draft
            let store = imported.store
            do {
                try store.claim(id: draft.descriptor.id)
                store.acknowledgePending(id: draft.descriptor.id)
                let lease = ShareDraftLease(id: draft.descriptor.id, store: store)
                guard selectItems(
                    draft.fileURLs,
                    access: lease,
                    pendingSelectionID: draft.descriptor.id
                ) else {
                    try? store.discard(id: draft.descriptor.id)
                    return
                }
                ToastCenter.shared.show(
                    SendPresentationText.photoImportReady(
                        count: draft.fileURLs.count,
                        language: uiLanguage
                    )
                )
            } catch {
                try? store.discard(id: draft.descriptor.id)
                ToastCenter.shared.show(error.localizedDescription)
            }
        case .failure(let error):
            if let selectionError = error as? ShareProviderSelectionError {
                ToastCenter.shared.show(
                    SendPresentationText.photoSelectionError(
                        selectionError,
                        language: uiLanguage
                    )
                )
            } else {
                ToastCenter.shared.show(error.localizedDescription)
            }
        }
    }

    private func cancelPhotoImport() {
        photoImporter?.cancel()
        photoImporter = nil
        photoImportItemNumber = 0
        photoImportItemCount = 0
    }

    #endif

    private func adoptSharedSelectionIfAvailable() {
        guard !browserShareOnly, !selectionMutationDisabled,
              let selection = model.pendingSendSelection else { return }
        if selection.id == selectedPendingSelectionID {
            model.consumePendingSendSelection(id: selection.id)
            return
        }
        guard selectItems(
            selection.fileURLs,
            access: selection.sourceAccess,
            pendingSelectionID: selection.id
        ) else { return }
        model.consumePendingSendSelection(id: selection.id)
        ToastCenter.shared.show(
            SendPresentationText.sharedSelectionReady(
                count: selection.fileURLs.count,
                language: uiLanguage
            )
        )
    }

    private func selectedSourceAccessForTransfer() -> AnyObject? {
        return selectedSourceAccess
    }

    private func handleImportedItems(_ result: Result<[URL], Error>) {
        do {
            let urls = try result.get()
            guard !urls.isEmpty else { return }
            guard try adoptUserSelectedItems(urls, expectedKind: .files) else { return }
            ToastCenter.shared.show(
                AppText.localized("send.selection.files_selected", language: uiLanguage)
            )
        } catch {
            ToastCenter.shared.show(error.localizedDescription)
        }
    }

    private func adoptUserSelectedItems(
        _ urls: [URL],
        expectedKind: ImportedSelectionKind = .any
    ) throws -> Bool {
        #if os(iOS)
        let accesses = urls.map(SecurityScopedResourceAccess.init)
        for (url, access) in zip(urls, accesses) {
            guard access.isActive || FileManager.default.isReadableFile(atPath: url.path) else {
                throw RuntimeSettingsError(
                    AppText.localized(
                        "send.selection.error.source_access",
                        language: uiLanguage
                    )
                )
            }
        }
        try validateImportedItems(urls, expectedKind: expectedKind)
        return selectItems(urls, access: SelectedResourceAccessGroup(accesses))
        #else
        try validateImportedItems(urls, expectedKind: expectedKind)
        return selectItems(urls)
        #endif
    }

    private func validateImportedItems(
        _ urls: [URL],
        expectedKind: ImportedSelectionKind
    ) throws {
        for url in urls {
            let values = try url.resourceValues(forKeys: [.isRegularFileKey, .isDirectoryKey])
            switch expectedKind {
            case .any:
                guard values.isRegularFile == true || values.isDirectory == true else {
                    throw RuntimeSettingsError(invalidSelectionMessage)
                }
            case .files:
                guard values.isRegularFile == true else {
                    throw RuntimeSettingsError(
                        AppText.localized(
                            "send.selection.error.folder_requires_button",
                            language: uiLanguage
                        )
                    )
                }
            case .folders:
                guard values.isDirectory == true else {
                    throw RuntimeSettingsError(
                        AppText.localized(
                            "send.selection.error.folders_only",
                            language: uiLanguage
                        )
                    )
                }
            }
        }
    }

    private func applyPathInput() {
        let raw = filePathInput.trimmed
        guard !raw.isEmpty else { return }

        let path = (raw as NSString).expandingTildeInPath
        guard FileManager.default.fileExists(atPath: path) else {
            ToastCenter.shared.show(AppText.localized("send.path.not_found", language: uiLanguage))
            return
        }

        guard selectItems([URL(fileURLWithPath: path)]) else { return }
        ToastCenter.shared.show(AppText.localized("send.path.selected", language: uiLanguage))
    }

    private func loadDroppedItems(_ providers: [NSItemProvider]) {
        guard !providers.isEmpty else { return }
        let group = DispatchGroup()
        let lock = NSLock()
        var loaded = Array<URL?>(repeating: nil, count: providers.count)
        for (index, provider) in providers.enumerated() {
            group.enter()
            _ = provider.loadObject(ofClass: URL.self) { url, _ in
                lock.lock()
                loaded[index] = url
                lock.unlock()
                group.leave()
            }
        }
        group.notify(queue: .main) {
            let urls = loaded.compactMap { $0 }
            guard urls.count == providers.count else {
                ToastCenter.shared.show(invalidSelectionMessage)
                return
            }
            do {
                _ = try adoptUserSelectedItems(urls)
            } catch {
                ToastCenter.shared.show(error.localizedDescription)
            }
        }
    }

    #if os(macOS)
    private func pasteClipboardSelection() {
        guard let content = clipboardSendContent() else {
            ToastCenter.shared.show(AppText.localized("send.clipboard.empty", language: uiLanguage))
            return
        }

        switch content {
        case .file(let url):
            do {
                guard try adoptUserSelectedItems([url]) else { return }
                ToastCenter.shared.show(
                    AppText.localized("send.clipboard.item_ready", language: uiLanguage)
                )
            } catch {
                ToastCenter.shared.show(error.localizedDescription)
            }
        case .image(let payload):
            do {
                let store = try ShareDraftStore.live()
                let draft = try store.stage(
                    data: payload.data,
                    contentTypeIdentifier: payload.contentTypeIdentifier,
                    mediaKind: .image,
                    preferredFileName: payload.preferredFileName
                )
                do {
                    try store.claim(id: draft.descriptor.id)
                    store.acknowledgePending(id: draft.descriptor.id)
                    let lease = ShareDraftLease(id: draft.descriptor.id, store: store)
                    guard selectItems(draft.fileURLs, access: lease) else {
                        try? store.discard(id: draft.descriptor.id)
                        return
                    }
                } catch {
                    try? store.discard(id: draft.descriptor.id)
                    throw error
                }
                ToastCenter.shared.show(
                    AppText.localized("send.clipboard.image_ready", language: uiLanguage)
                )
            } catch {
                ToastCenter.shared.show(error.localizedDescription)
            }
        }
    }

    private func chooseSendItems() -> [URL] {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = true
        return panel.runModal() == .OK ? panel.urls : []
    }
    #endif

    private func startRoomSend(
        code: String,
        settings: EnvoixRuntimeSettings,
        selectedPaths: [String]? = nil,
        sourceAccess: AnyObject? = nil
    ) {
        let paths = selectedPaths ?? selectedItems.map(\.path)
        let access = selectedPaths == nil ? selectedSourceAccessForTransfer() : sourceAccess
        viewModel.startSendingManifestWithRoom(
            selectedPaths: paths,
            code: code,
            settings: settings,
            sourceAccess: access,
            nearbyWifiAwareDeviceID: nearbySelection?.nearbyWifiAwareDeviceID,
            rememberLabel: rememberAfterPairing ? rememberLabel : nil
        )
    }

    private func startInviteSend(invite: String, settings: EnvoixRuntimeSettings) {
        let access = selectedSourceAccessForTransfer()
        viewModel.startSendingManifestWithInvite(
            selectedPaths: selectedItems.map(\.path),
            invite: invite,
            settings: settings,
            sourceAccess: access,
            nearbyWifiAwareDeviceID: nearbySelection?.nearbyWifiAwareDeviceID,
            rememberLabel: rememberAfterPairing ? rememberLabel : nil
        )
    }

    private func startTokenSend(token: String, settings: EnvoixRuntimeSettings) {
        let access = selectedSourceAccessForTransfer()
        viewModel.startSendingManifestWithToken(
            selectedPaths: selectedItems.map(\.path),
            token: token,
            settings: settings,
            sourceAccess: access
        )
    }

    private func cancelNearbyInviteDelivery() {
        nearbyInviteDelivery.cancel()
    }

    private func primaryButtonAction() {
        if viewModel.isPreparingManifest {
            _ = viewModel.cancelManifestPreparation()
        } else {
            primaryAction()
        }
    }

    private func primaryAction() {
        guard !viewModel.isBusy,
              !viewModel.isFinalizing,
              !isQueueingRememberedRoom,
              !nearbyInviteDelivery.isDelivering else { return }
        guard !selectedItems.isEmpty else { return }
        do {
            if let relationshipID = rememberedRoomRelationshipID {
                isQueueingRememberedRoom = true
                onRoomOfferPendingChange?(true)
                Task { @MainActor in
                    do {
                        _ = try await viewModel.queuePreparedManifestForRememberedRoom(
                            relationshipID: relationshipID
                        )
                        isQueueingRememberedRoom = false
                        onRoomOfferPendingChange?(false)
                        onRememberedRoomQueued?()
                    } catch {
                        isQueueingRememberedRoom = false
                        onRoomOfferPendingChange?(false)
                        ToastCenter.shared.show(error.localizedDescription)
                    }
                }
                return
            }
            if let roomControlOffer {
                guard let roomControlEndpoint else {
                    throw RuntimeSettingsError(AppText.localized(
                        "send.error.room_route_unavailable",
                        language: uiLanguage
                    ))
                }
                let settings = try RuntimeSettingsProvider.make(
                    concurrentTransfers: concurrentTransfers,
                    language: language,
                    serverURL: roomControlEndpoint.broker,
                    relayURL: roomControlEndpoint.relay,
                    candidatesAllow: candidatesAllow,
                    candidatesDeny: candidatesDeny,
                    speedLimit: speedLimit
                )
                let pairingInvite = try makePairingInvite(
                    role: .send,
                    broker: roomControlEndpoint.broker,
                    relay: roomControlEndpoint.relay
                )
                let summary = viewModel.preparedInventorySummary
                let offeredPaths = selectedItems.map(\.path)
                let offeredSourceAccess = selectedSourceAccessForTransfer()
                let offerID = UUID().uuidString.lowercased()
                let offer = RoomControlTransferOffer(
                    id: offerID,
                    transferInvite: pairingInvite.payload,
                    rootNames: viewModel.preparedInventoryRoots.prefix(3).map(\.name),
                    itemCount: (summary?.fileCount ?? 0) + (summary?.directoryCount ?? 0),
                    directoryCount: summary?.directoryCount ?? 0,
                    totalBytes: summary?.totalPlaintextBytes ?? 0
                )
                pendingRoomOfferID = offerID
                onRoomOfferPendingChange?(true)
                roomControlOffer(offer) { accepted in
                    DispatchQueue.main.async {
                        guard pendingRoomOfferID == offerID else { return }
                        pendingRoomOfferID = nil
                        onRoomOfferPendingChange?(false)
                        guard accepted else {
                            ToastCenter.shared.show(
                                AppText.localized(
                                    "send.error.room_offer_declined",
                                    language: uiLanguage
                                )
                            )
                            return
                        }
                        startRoomSend(
                            code: pairingInvite.roomCode,
                            settings: settings,
                            selectedPaths: offeredPaths,
                            sourceAccess: offeredSourceAccess
                        )
                    }
                }
                return
            }
            let settings = try RuntimeSettingsProvider.make(
                concurrentTransfers: concurrentTransfers,
                language: language,
                serverURL: serverURL,
                relayURL: relayURL,
                candidatesAllow: candidatesAllow,
                candidatesDeny: candidatesDeny,
                speedLimit: speedLimit
            )
            switch mode {
            case .room:
                let input = invite.trimmed
                if input.isEmpty {
                    let pairingInvite = try activeSendPairingInvite()
                    nearbyInviteDelivery.deliver(
                        invite: pairingInvite.payload,
                        using: nearbyInviteOffer
                    ) {
                        startRoomSend(
                            code: pairingInvite.roomCode,
                            settings: settings
                        )
                    }
                } else {
                    guard input.hasPrefix(inviteV2URLPrefix) else {
                        throw RuntimeSettingsError(AppText.localized(
                            "transfer.pairing.enter_complete_error",
                            language: uiLanguage
                        ))
                    }
                    let parsed = try parsePairingInviteForRole(
                        input: input,
                        localRole: .send
                    )
                    invite = input
                    mode = .invite
                    startInviteSend(
                        invite: input,
                        settings: try runtimeSettings(for: parsed)
                    )
                }
            case .invite:
                guard invite.trimmed.hasPrefix(inviteV2URLPrefix) else {
                    throw RuntimeSettingsError(AppText.localized(
                        "transfer.pairing.enter_complete_error",
                        language: uiLanguage
                    ))
                }
                let parsed = try parsePairingInviteForRole(input: invite.trimmed, localRole: .send)
                startInviteSend(
                    invite: invite.trimmed,
                    settings: try runtimeSettings(for: parsed)
                )
            case .token:
                startTokenSend(
                    token: token.trimmed,
                    settings: settings
                )
            case .remembered:
                #if os(macOS)
                guard let peer = selectedRememberedPeer else { return }
                let rememberedSettings = try RuntimeSettingsProvider.make(
                    concurrentTransfers: concurrentTransfers,
                    language: language,
                    serverURL: peer.broker,
                    relayURL: peer.relay,
                    candidatesAllow: candidatesAllow,
                    candidatesDeny: candidatesDeny,
                    speedLimit: speedLimit
                )
                viewModel.startSendingManifestToRememberedPeer(
                    selectedPaths: selectedItems.map(\.path),
                    peer: peer,
                    settings: rememberedSettings,
                    sourceAccess: selectedSourceAccessForTransfer()
                )
                #else
                return
                #endif
            }
        } catch {
            viewModel.handleFailed(error.localizedDescription)
        }
    }

    #if os(macOS)
    private func refreshRememberedPeers() {
        rememberedPeers = (try? RememberedPeerStore.shared.peers()) ?? []
        if let selectedRememberedPeer,
           !rememberedPeers.contains(where: { $0.id == selectedRememberedPeer.id }) {
            self.selectedRememberedPeer = nil
            if mode == .remembered { mode = .room }
        }
    }
    #endif

}

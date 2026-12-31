import XCTest
import UIKit

final class ManifestV2AppUITests: XCTestCase {
    private var app: XCUIApplication!

    override func setUp() {
        super.setUp()
        continueAfterFailure = false
    }

    func testEnglishSendAndReceiveExposeCanonicalInventoryControls() {
        launch(
            language: "en",
            locale: "en_US",
            extraArguments: ["--ui-testing-discovery-fixtures"]
        )
        assertCanonicalInventoryControls(
            expectedScanLabel: "Scan QR",
            expectedFileLabel: "Files",
            expectedFolderLabel: "Folder"
        )
    }

    func testSimplifiedChineseSendAndReceiveExposeCanonicalInventoryControls() {
        launch(
            language: "zh-Hans",
            locale: "zh_CN",
            extraArguments: ["--ui-testing-discovery-fixtures"]
        )
        assertCanonicalInventoryControls(
            expectedScanLabel: "扫描二维码",
            expectedFileLabel: "文件",
            expectedFolderLabel: "文件夹"
        )
    }

    func testBrowserShareRequiresASelectionWithoutOpeningAPairingRoom() {
        for (language, locale, title) in [
            ("en", "en_US", "Share in a browser"),
            ("zh-Hans", "zh_CN", "通过浏览器分享"),
        ] {
            launch(
                language: language,
                locale: locale,
                extraArguments: ["--ui-testing-discovery-fixtures"]
            )
            let share = button("connect_browser_share")
            share.assertExists()
            XCTAssertEqual(share.label, title)
            share.tap()

            button("send_file_picker").assertExists()
            button("send_folder_picker").assertExists()
            let start = button("browser_share_start")
            start.assertExists()
            XCTAssertFalse(start.isEnabled)
            XCTAssertFalse(element("browser_share_url").exists)
            XCTAssertFalse(element("send_room_qr").exists)
            XCTAssertFalse(element("send_start_button").exists)
            button("mobile_sheet_done").tap()
            element("connection_hub").assertExists()
            XCTAssertFalse(element("one_time_room").exists)
            app.terminate()
        }
    }

    func testNearbySendHandoffKeepsEverySourcePickerUsable() {
        for (pickerIdentifier, sheetIdentifier) in [
            ("send_photo_picker", "send_photo_picker_sheet"),
            ("send_file_picker", "send_file_picker_sheet"),
            ("send_folder_picker", "send_folder_picker_sheet"),
        ] {
            launch(
                language: "en",
                locale: "en_US",
                extraArguments: ["--ui-testing-discovery-fixtures"]
            )
            element("connection_hub").assertExists()
            openNearbySend()
            assertPickerCanPresent(
                from: pickerIdentifier,
                sheetIdentifier: sheetIdentifier
            )
            app.terminate()
        }
    }

    func testActivityAndSettingsAreSeparatePages() {
        launch(
            language: "en",
            locale: "en_US",
            extraArguments: ["--ui-testing-discovery-fixtures"]
        )

        element("connection_hub").assertExists()
        pressToolbarButton("open_activity")
        element("activity_page").assertExists()
        pressToolbarButton("mobile_page_back")
        element("connection_hub").assertExists()

        pressToolbarButton("open_settings")
        element("settings_page").assertExists()
        pressToolbarButton("mobile_page_back")
        element("connection_hub").assertExists()

        openNearbyRoom()
        pressToolbarButton("open_activity")
        element("activity_page").assertExists()
        pressToolbarButton("mobile_page_back")
        element("one_time_room").assertExists()

        pressToolbarButton("open_settings")
        element("settings_page").assertExists()
        pressToolbarButton("mobile_page_back")
        element("one_time_room").assertExists()
    }

    private func pressToolbarButton(_ identifier: String) {
        // iOS can expose the toolbar wrapper and its button with the same id.
        app.navigationBars.buttons[identifier].pressWhenReady()
    }

    func testIPadRegularWidthUsesPersistentSidebarNavigation() throws {
        guard UIDevice.current.userInterfaceIdiom == .pad else {
            throw XCTSkip("iPad-only adaptive navigation evidence")
        }
        launch(
            language: "en",
            locale: "en_US",
            extraArguments: ["--ui-testing-discovery-fixtures"]
        )

        element("ipad_sidebar").assertExists()
        button("ipad_new_window").assertExists()
        // A SwiftUI Label gives its icon and text the same identifier.
        // The containing cell owns selection, even when the icon is first.
        for (row, page) in [
            ("ipad_sidebar_activity", "activity_page"),
            ("ipad_sidebar_settings", "settings_page"),
            ("ipad_sidebar_connect", "connection_hub"),
        ] {
            app.cells.containing(.any, identifier: row).firstMatch.pressWhenReady()
            element(page).assertExists()
        }
    }

    func testNearbyAvailabilityMenuStopsAndRestartsTheVisibleList() {
        launch(
            language: "en",
            locale: "en_US",
            extraArguments: ["--ui-testing-discovery-fixtures"]
        )

        element("connection_hub").assertExists()
        let nearbyPeer = element("nearby_peer_card")
        nearbyPeer.assertExists()

        element("nearby_visibility_menu").tap()
        app.buttons["Turn Nearby off"].tap()
        XCTAssertTrue(nearbyPeer.waitForNonExistence(timeout: 5))

        element("nearby_visibility_menu").tap()
        app.buttons["On while app is open"].tap()
        element("nearby_peer_card").assertExists()
    }

    func testUnverifiedNearbyOfferRequiresExplicitAcceptance() {
        launch(
            language: "en",
            locale: "en_US",
            extraArguments: [
                "--ui-testing-discovery-fixtures",
                "--ui-testing-incoming-nearby-offer",
            ]
        )

        element("connection_hub").assertExists()
        XCTAssertFalse(element("one_time_room").exists)
        let accept = app.alerts
            .descendants(matching: .any)
            .matching(NSPredicate(format: "label == %@", "Accept"))
            .firstMatch
        accept.assertExists()
        accept.tap()

        element("one_time_room").assertExists()
        element("room_context_unverified").assertExists()
        element("receive_content_scroll").assertExists()
    }

    private func launch(
        language: String,
        locale: String,
        extraArguments: [String] = []
    ) {
        app = XCUIApplication()
        app.launchArguments = [
            "--ui-testing",
            "-envoix.language", language,
            "-envoix.nearby.visibility", "whileAppOpen",
            "-AppleLanguages", "(\(language))",
            "-AppleLocale", locale,
        ] + extraArguments
        app.launch()
    }

    private func assertCanonicalInventoryControls(
        expectedScanLabel: String,
        expectedFileLabel: String,
        expectedFolderLabel: String
    ) {
        element("connection_hub").assertExists()
        let scanButton = button("connect_scan_qr")
        scanButton.assertExists()
        XCTAssertEqual(scanButton.label, expectedScanLabel)
        button("connect_enter_code").assertExists()
        element("room_qr_toggle").assertExists()
        element("nearby_display_name").assertExists()
        element("nearby_visibility_menu").assertExists()

        openNearbySend()
        element("send_photo_picker").assertExists()
        let filePicker = element("send_file_picker")
        filePicker.assertExists()
        XCTAssertEqual(filePicker.label, expectedFileLabel)
        let folderPicker = element("send_folder_picker")
        folderPicker.assertExists()
        XCTAssertEqual(folderPicker.label, expectedFolderLabel)
        element("send_selection_limit").assertExists()
        // A new one-time room never adopts another room's unstarted draft.
        element("send_start_button").assertExists()

        button("mobile_sheet_done").tap()
        element("one_time_room").assertExists()
    }

    private func openNearbyRoom() {
        button("nearby_peer_card").pressWhenReady()
        element("one_time_room").assertExists()
        element("room_context_authenticated").assertExists()
    }

    private func openNearbySend() {
        openNearbyRoom()
        button("room_add_files").pressWhenReady()
        element("send_content_scroll").assertExists()
        XCTAssertFalse(element("nearby_invite_delivery_progress").exists)
    }

    private func assertPickerCanPresent(
        from identifier: String,
        sheetIdentifier: String
    ) {
        button(identifier).pressWhenReady()

        // System picker remote views can keep their covered source marked
        // hittable. The app-owned sheet is the stable handoff contract.
        element(sheetIdentifier).assertExists()
    }

    private func element(_ identifier: String) -> XCUIElement {
        app.descendants(matching: .any)
            .matching(identifier: identifier)
            .firstMatch
    }

    private func button(_ identifier: String) -> XCUIElement {
        // Xcode 26 can report SwiftUI buttons as PopUpButton through modern
        // accessibility attributes while the legacy query still says Button.
        // Query by the app's stable identifier instead of that synthesized
        // subtype so the same test binary works across simulator runtimes.
        element(identifier)
    }
}

private extension XCUIElement {
    func pressWhenReady(file: StaticString = #filePath, line: UInt = #line) {
        assertExists(file: file, line: line)
        XCTAssertTrue(isEnabled, file: file, line: line)
        XCTAssertTrue(isHittable, file: file, line: line)
        // Send a single deliberate touch. Retrying could open a second
        // room or picker if the first presentation is still pending.
        let pressDuration: TimeInterval = 0.15
        press(forDuration: pressDuration)
    }

    func assertExists(timeout: TimeInterval = 5, file: StaticString = #filePath, line: UInt = #line) {
        XCTAssertTrue(waitForExistence(timeout: timeout), file: file, line: line)
    }
}

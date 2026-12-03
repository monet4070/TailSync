import AppKit
import UserNotifications
import XCTest
@testable import TailSync

@MainActor
final class AppBehaviorTests: XCTestCase {
    func testArrivalNotificationsContainOnlyLocalizedTypeAndSourceAndArePassive() {
        let originalLanguage = Loc.shared.lang
        defer { Loc.shared.lang = originalLanguage }
        for (language, expected) in [("zh-CN", "来自 MacBook 的文本"), ("en", "Text from MacBook")] {
            Loc.shared.lang = language
            let content = RuntimeNotificationPolicy.arrivalContent(type: "text", sourcePeer: "MacBook")
            XCTAssertEqual(content.body, expected)
            XCTAssertEqual(content.interruptionLevel, .passive)
            XCTAssertNil(content.sound)
        }
        XCTAssertEqual(RuntimeNotificationPolicy.runtimeContent(level: "error").interruptionLevel, .active)
        XCTAssertEqual(RuntimeNotificationPolicy.runtimeContent(level: "info").interruptionLevel, .passive)
        Loc.shared.lang = "zh-CN"
        XCTAssertEqual(RuntimeNotificationPolicy.arrivalContent(type: "text", sourcePeer: "MacBook", count: 3).body,
                       "已收到来自 MacBook 的 3 项内容")
        XCTAssertEqual(RuntimeNotificationPolicy.runtimeContent(level: "error", code: "clipboardUpdateFailed").body,
                       "内容已保存，但未能更新剪贴板。")
        XCTAssertEqual(RuntimeNotificationPolicy.arrivalContent(type: "lazy", sourcePeer: "MacBook", count: 3).body,
                       "可粘贴来自 MacBook 的内容；粘贴后保存到历史记录。")
        XCTAssertTrue(RuntimeNotificationPolicy.runtimeContent(level: "warning", code: "lazyPasteFailed").body.contains("重新复制"))
        XCTAssertEqual(RuntimeNotificationPolicy.runtimeContent(level: "error", code: "unknown-code").body,
                       "操作未能完成，请打开 TailSync 查看运行状态。")
    }

    func testNotificationCursorRecoveryDetectsGapsAndRestarts() {
        // A cursor still inside the readable window is fine.
        XCTAssertEqual(
            RuntimeNotificationPolicy.notificationCursorRecovery(
                cursor: 10, earliestAvailable: 6,
                previousServiceInstance: 7, serviceInstance: 7),
            .contiguous)
        // A cursor below the window means events were evicted unread.
        XCTAssertEqual(
            RuntimeNotificationPolicy.notificationCursorRecovery(
                cursor: 2, earliestAvailable: 6,
                previousServiceInstance: 7, serviceInstance: 7),
            .gap(missed: 3))
        // A changed service instance means the daemon restarted and the cursor space
        // was reset, regardless of the window.
        XCTAssertEqual(
            RuntimeNotificationPolicy.notificationCursorRecovery(
                cursor: 10, earliestAvailable: 6,
                previousServiceInstance: 7, serviceInstance: 8),
            .daemonRestarted)
        // A zero earliest id is the policy's defensive default (no readable window
        // reported); the snapshot contract makes the field required, so this is not an
        // older-daemon compatibility path.
        XCTAssertEqual(
            RuntimeNotificationPolicy.notificationCursorRecovery(
                cursor: 2, earliestAvailable: 0,
                previousServiceInstance: nil, serviceInstance: 0),
            .contiguous)
    }

    func testSingleInstanceLockAllowsOnlyOneOwner() throws {
        let lockURL = FileManager.default.temporaryDirectory
            .appendingPathComponent("tailsync-single-instance-\(UUID().uuidString).lock")
        defer { try? FileManager.default.removeItem(at: lockURL) }

        let first = SingleInstanceLock(lockFileURL: lockURL)
        let second = SingleInstanceLock(lockFileURL: lockURL)

        XCTAssertTrue(try first.acquire())
        XCTAssertFalse(try second.acquire())

        first.release()
        XCTAssertTrue(try second.acquire())
        second.release()
    }

    func testInteractiveContentDoesNotMakeTheWindowDraggable() {
        let window = NSWindow()

        TailSyncWindowPolicy.configure(window)

        XCTAssertFalse(window.isMovableByWindowBackground)
    }

    func testSettingsRedirectKeepsTheStatusItemWindowOpen() throws {
        _ = NSApplication.shared
        let statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        defer { NSStatusBar.system.removeStatusItem(statusItem) }
        let statusWindow = try XCTUnwrap(statusItem.button?.window)
        XCTAssertLessThanOrEqual(statusWindow.frame.width, 100)
        XCTAssertFalse(SettingsRedirectWindowPolicy.shouldClose(
            statusWindow, customSettingsWindow: nil
        ))

        let nativeSettingsWindow = NSWindow()
        nativeSettingsWindow.title = "Settings"
        XCTAssertTrue(SettingsRedirectWindowPolicy.shouldClose(
            nativeSettingsWindow, customSettingsWindow: nil
        ))
        XCTAssertFalse(SettingsRedirectWindowPolicy.shouldClose(
            nativeSettingsWindow, customSettingsWindow: nativeSettingsWindow
        ))
    }

    func testStatusMenuOpensHistoryForAppKitDefinedLeftClick() {
        XCTAssertTrue(StatusMenuClickPolicy.opensHistory(for: .leftMouseDown))
        XCTAssertTrue(StatusMenuClickPolicy.opensHistory(for: .mouseMoved))
        XCTAssertTrue(StatusMenuClickPolicy.opensHistory(for: .appKitDefined))
        XCTAssertFalse(StatusMenuClickPolicy.opensHistory(for: .rightMouseDown))
        XCTAssertFalse(StatusMenuClickPolicy.opensHistory(for: .rightMouseUp))
        XCTAssertFalse(StatusMenuClickPolicy.opensHistory(for: .leftMouseDown, modifiers: [.control]))
        XCTAssertFalse(StatusMenuClickPolicy.opensHistory(for: .leftMouseUp, modifiers: [.control, .shift]))
        XCTAssertFalse(StatusMenuClickPolicy.opensHistory(for: .appKitDefined, modifiers: [.control]))
        XCTAssertTrue(StatusMenuClickPolicy.opensHistory(for: .leftMouseDown, modifiers: [.shift]))
        XCTAssertFalse(StatusMenuClickPolicy.opensHistory(for: nil))
    }

    func testBackgroundUpdateCheckDoesNotPresentUnlessUserRequestsSameCheck() {
        var check = UpdateCheckInteraction()
        XCTAssertTrue(check.request(interactive: false))
        XCTAssertFalse(check.finish())
        XCTAssertTrue(check.request(interactive: false))
        XCTAssertFalse(check.request(interactive: true))
        XCTAssertTrue(check.finish())
        XCTAssertTrue(check.request(interactive: true))
        XCTAssertTrue(check.finish())
    }

    func testChangingLanguagePublishesTheLocaleChangeNotification() {
        _ = NSApplication.shared
        let loc = Loc.shared
        let originalLanguage = loc.lang
        let targetLanguage = originalLanguage == "zh-CN" ? "en" : "zh-CN"
        let changed = expectation(
            forNotification: .tailSyncLocaleChanged,
            object: nil
        ) { _ in
            Loc.shared.lang == targetLanguage
        }

        loc.lang = targetLanguage
        wait(for: [changed], timeout: 0.25)
        loc.lang = originalLanguage
    }

    func testApiServerErrorsPreserveTheirDiagnosticMessage() {
        let error = ApiError.serverError("Remote diagnostic details")

        XCTAssertEqual(error.localizedDescription, "Remote diagnostic details")
    }

    func testDaemonShutdownPolicyKeepsInteractiveExitUnderTwoSeconds() {
        XCTAssertLessThan(DaemonShutdownPolicy.maximumWait, 2)
        XCTAssertLessThanOrEqual(DaemonShutdownPolicy.pollInterval, 0.05)
    }

    func testKeychainAuthorizationWaitAndDeniedStartupDoNotTriggerRelaunches() {
        var recovery = DaemonRecoveryPolicy()
        recovery.didLaunch()
        // Several minutes of watchdog ticks must leave a pending system dialog
        // alone. A cancelled startup has the same absent API response.
        for _ in 0..<100 {
            XCTAssertFalse(recovery.observePing(alive: false))
        }
        XCTAssertFalse(recovery.hasResponded)
    }

    func testDaemonRecoveryStartsAfterReadinessAndResetsOnEveryLaunch() {
        var recovery = DaemonRecoveryPolicy()
        XCTAssertFalse(recovery.observePing(alive: true))
        XCTAssertTrue(recovery.hasResponded)
        XCTAssertFalse(recovery.observePing(alive: false))
        // A successful ping breaks a sequence of failures.
        XCTAssertFalse(recovery.observePing(alive: true))
        XCTAssertFalse(recovery.observePing(alive: false))
        XCTAssertTrue(recovery.observePing(alive: false))

        recovery.didLaunch()
        XCTAssertFalse(recovery.hasResponded)
        for _ in 0..<100 {
            XCTAssertFalse(recovery.observePing(alive: false))
        }
    }

    func testTerminationPreventsAllDaemonActivity() {
        XCTAssertTrue(
            DaemonLifecyclePolicy.allowsDaemonActivity(terminationInProgress: false)
        )
        XCTAssertFalse(
            DaemonLifecyclePolicy.allowsDaemonActivity(terminationInProgress: true)
        )
    }

    func testIrohRouteRttCapabilityDefaultsAndExplicitValues() throws {
        let iroh = try JSONDecoder().decode(
            ApiClient.PeerSnapshot.Route.self,
            from: Data(#"{"interface":"iroh","address":"endpoint"}"#.utf8)
        )
        let lan = try JSONDecoder().decode(
            ApiClient.PeerSnapshot.Route.self,
            from: Data(#"{"interface":"lan","address":"192.168.1.2"}"#.utf8)
        )
        let irohCandidate = try JSONDecoder().decode(
            ApiClient.PeerSnapshot.Candidate.self,
            from: Data(#"{"interface":"iroh","address":"endpoint"}"#.utf8)
        )
        let lanCandidate = try JSONDecoder().decode(
            ApiClient.PeerSnapshot.Candidate.self,
            from: Data(#"{"interface":"lan","address":"192.168.1.2"}"#.utf8)
        )
        let capableIroh = try JSONDecoder().decode(
            ApiClient.PeerSnapshot.Route.self,
            from: Data(#"{"interface":"iroh","address":"endpoint","rtt_capable":true}"#.utf8)
        )
        let capableIrohCandidate = try JSONDecoder().decode(
            ApiClient.PeerSnapshot.Candidate.self,
            from: Data(#"{"interface":"iroh","address":"endpoint","rtt_capable":true}"#.utf8)
        )

        XCTAssertFalse(iroh.rttCapable)
        XCTAssertTrue(lan.rttCapable)
        XCTAssertFalse(irohCandidate.rttCapable)
        XCTAssertTrue(lanCandidate.rttCapable)
        XCTAssertTrue(capableIroh.rttCapable)
        XCTAssertTrue(capableIrohCandidate.rttCapable)
    }

    func testPeerLatencyPlanPreservesCoreRouteOrder() {
        let routes = [
            PeerLatencyTestTarget(
                id: "tailscale", address: "100.64.0.2", interface: "tailscale", rttCapable: true),
            PeerLatencyTestTarget(
                id: "unsupported-iroh", address: "old-endpoint", interface: "iroh", rttCapable: false),
            PeerLatencyTestTarget(
                id: "lan", address: "192.168.1.2", interface: "lan", rttCapable: true),
            PeerLatencyTestTarget(
                id: "empty", address: "", interface: "lan", rttCapable: true),
            PeerLatencyTestTarget(
                id: "iroh", address: "endpoint", interface: "iroh", rttCapable: true),
        ]

        let plan = PeerLatencyTestPlan.orderedTargets(routes)

        XCTAssertEqual(plan.map(\.id), ["tailscale", "lan", "iroh"])
    }

    func testPeerLatencyPlanDeduplicatesRepeatedRouteIdentifiers() {
        let routes = [
            PeerLatencyTestTarget(
                id: "same-route", address: "192.168.1.2", interface: "lan", rttCapable: true),
            PeerLatencyTestTarget(
                id: "same-route", address: "192.168.1.2", interface: "lan", rttCapable: true),
        ]

        XCTAssertEqual(PeerLatencyTestPlan.orderedTargets(routes).map(\.id), ["same-route"])
    }

    func testUnknownConnectionModeFallsBackToAutomatic() throws {
        let data = Data("""
        {
          "notifications_enabled": true,
          "progress_bar_enabled": true,
          "history_limit": 100,
          "enabled_peers": {},
          "theme": "system",
          "language": "en",
          "connection_mode": "future_mode"
        }
        """.utf8)

        let settings = try JSONDecoder().decode(AppSettings.self, from: data)

        XCTAssertEqual(settings.connection_mode, "auto")
    }

    func testIrohOnlyConnectionModeDecodesWithoutFallingBack() throws {
        let data = Data("""
        {
          "notifications_enabled": true,
          "progress_bar_enabled": true,
          "history_limit": 100,
          "enabled_peers": {},
          "language": "en",
          "connection_mode": "iroh_only"
        }
        """.utf8)

        let settings = try JSONDecoder().decode(AppSettings.self, from: data)

        XCTAssertEqual(settings.connection_mode, "iroh_only")
    }

    func testPairingRejectionsExplainHowToOpenTheOtherDevice() {
        let loc = Loc.shared
        let originalLanguage = loc.lang
        defer { loc.lang = originalLanguage }

        loc.lang = "en"
        XCTAssertTrue(
            ApiError.serverError("Pairing window is closed")
                .pairingErrorDescription.contains("Allow pairing")
        )
        XCTAssertTrue(Loc.t("settings.pairingInstruction").contains("Allow pairing"))

        loc.lang = "zh-CN"
        XCTAssertTrue(
            ApiError.serverError("IO error: Connection reset by peer")
                .pairingErrorDescription.contains("允许配对")
        )
        XCTAssertTrue(
            ApiError.serverError("Pairing handshake timed out")
                .pairingErrorDescription.contains("允许配对")
        )
        XCTAssertTrue(
            ApiError.serverError("Pairing handshake failed: Peer identity mismatch for laptop")
                .pairingErrorDescription.contains("设备身份")
        )
        XCTAssertTrue(
            ApiError.pairingErrorDescription("Peer identity mismatch for laptop")
                .contains("设备身份")
        )
        XCTAssertTrue(Loc.t("settings.pairingInstruction").contains("允许配对"))
    }

    func testPairingStatusPollingDoesNotDependOnSwiftUISceneActivity() {
        var peerRefreshTicks = 0

        let backgroundPlan = SettingsPollingPolicy.next(
            applicationIsActive: false,
            peerRefreshTicks: &peerRefreshTicks
        )

        XCTAssertTrue(backgroundPlan.refreshPairingStatus)
        XCTAssertFalse(backgroundPlan.refreshPeers)
        XCTAssertEqual(peerRefreshTicks, 0)

        for _ in 0..<4 {
            let plan = SettingsPollingPolicy.next(
                applicationIsActive: true,
                peerRefreshTicks: &peerRefreshTicks
            )
            XCTAssertTrue(plan.refreshPairingStatus)
            XCTAssertFalse(plan.refreshPeers)
        }
        let fifthActivePlan = SettingsPollingPolicy.next(
            applicationIsActive: true,
            peerRefreshTicks: &peerRefreshTicks
        )
        XCTAssertTrue(fifthActivePlan.refreshPairingStatus)
        XCTAssertTrue(fifthActivePlan.refreshPeers)
        XCTAssertEqual(peerRefreshTicks, 0)
    }

    func testHistoryPreviewTargetUsesFirstFileForCollapsedBatch() throws {
        let entries = try [
            makeHistoryEntry(id: 101, batchId: "batch-a", batchIndex: 0),
            makeHistoryEntry(id: 102, batchId: "batch-a", batchIndex: 1),
            makeHistoryEntry(id: 103, batchId: "batch-a", batchIndex: 2)
        ]

        XCTAssertEqual(
            historyPreviewTargetId(
                focusedId: 102,
                entries: entries,
                expandedBatchIds: []
            ),
            101
        )
    }

    func testHistoryPreviewTargetUsesFocusedFileWhenBatchExpanded() throws {
        let entries = try [
            makeHistoryEntry(id: 201, batchId: "batch-b", batchIndex: 0),
            makeHistoryEntry(id: 202, batchId: "batch-b", batchIndex: 1)
        ]

        XCTAssertEqual(
            historyPreviewTargetId(
                focusedId: 202,
                entries: entries,
                expandedBatchIds: ["batch-b"]
            ),
            202
        )
    }

    func testHistoryPreviewTargetHandlesStandaloneAndMissingRows() throws {
        let entries = try [makeHistoryEntry(id: 301)]

        XCTAssertEqual(
            historyPreviewTargetId(
                focusedId: 301,
                entries: entries,
                expandedBatchIds: []
            ),
            301
        )
        XCTAssertNil(
            historyPreviewTargetId(
                focusedId: 999,
                entries: entries,
                expandedBatchIds: []
            )
        )
    }

    func testHistoryPreviewStringsExistInBothSupportedLanguages() {
        let loc = Loc.shared
        let originalLanguage = loc.lang
        defer { loc.lang = originalLanguage }
        let keys = [
            "history.preview.title",
            "history.preview.loading",
            "settings.launchAtLogin",
            "settings.launchAtLoginApproval",
            "settings.launchAtLoginOpenSettings",
            "settings.launchAtLoginError",
            "history.preview.error",
            "history.preview.close",
            "history.preview.previousItem",
            "history.preview.nextItem",
            "history.preview.restore",
            "history.preview.restored",
            "history.preview.restoreFailed",
            "history.preview.retry",
            "history.preview.tooLargeTitle",
            "history.preview.tooLargeMessage",
            "history.preview.unsupportedTitle",
            "history.preview.unsupportedMessage",
            "history.preview.corruptTitle",
            "history.preview.corruptMessage",
            "history.preview.decryptTitle",
            "history.preview.decryptMessage",
            "history.preview.unavailableTitle",
            "history.preview.unavailableMessage",
            "history.preview.unknownType",
            "history.preview.plainText",
            "history.preview.code",
            "history.preview.markdown",
            "history.preview.search",
            "history.preview.previousMatch",
            "history.preview.nextMatch",
            "history.preview.wrapLines",
            "history.preview.decreaseFont",
            "history.preview.increaseFont",
            "history.preview.copyAll",
            "history.preview.lines",
            "history.preview.characters",
            "history.preview.fit",
            "history.preview.actualSize",
            "history.preview.rotate",
            "history.preview.transparency",
            "history.preview.thumbnails",
            "history.windowPin",
            "history.windowUnpin"
        ]

        for language in ["en", "zh-CN"] {
            loc.lang = language
            for key in keys {
                XCTAssertFalse(Loc.t(key).isEmpty)
                XCTAssertNotEqual(Loc.t(key), key)
            }
        }
    }

    func testThemeVersionConfirmationStringsExistInBothSupportedLanguages() {
        let loc = Loc.shared
        let originalLanguage = loc.lang
        defer { loc.lang = originalLanguage }
        let keys = [
            "settings.themePackageCandidateVersion",
            "settings.themePackageReplaceTitle",
            "settings.themePackageDowngradeTitle"
        ]

        for language in ["en", "zh-CN"] {
            loc.lang = language
            for key in keys {
                XCTAssertNotEqual(Loc.t(key), key)
            }
        }
    }

    private func makeHistoryEntry(
        id: Int64,
        batchId: String? = nil,
        batchIndex: Int? = nil
    ) throws -> HistoryEntry {
        var json = """
        {
          "id": \(id),
          "timestamp": "2026-01-01T00:00:00Z",
          "type": "file",
          "description": "file-\(id)",
          "data_hash": "hash-\(id)",
          "size_bytes": 1,
          "source_peer": "local",
          "category": "file",
          "categories": ["file"],
          "batch_status": "complete"
        }
        """
        if let batchId, let batchIndex {
            json = """
            {
              "id": \(id),
              "timestamp": "2026-01-01T00:00:00Z",
              "type": "file",
              "description": "file-\(id)",
              "data_hash": "hash-\(id)",
              "size_bytes": 1,
              "source_peer": "local",
              "category": "file",
              "categories": ["file"],
              "batch_id": "\(batchId)",
              "batch_index": \(batchIndex),
              "batch_total": 3,
              "batch_count": 3,
              "batch_status": "complete"
            }
            """
        }
        return try JSONDecoder().decode(HistoryEntry.self, from: Data(json.utf8))
    }

    func testConfigureApplicationMenuRedirectsSettingsKeyEquivalent() {
        let delegate = AppDelegate()
        let mainMenu = NSMenu()
        let appMenuItem = NSMenuItem()
        let appMenu = NSMenu(title: "TailSync")
        let settingsItem = NSMenuItem(title: "Settings…", action: nil, keyEquivalent: ",")
        appMenu.addItem(settingsItem)
        appMenuItem.submenu = appMenu
        mainMenu.addItem(appMenuItem)
        NSApp.mainMenu = mainMenu

        let expectation = expectation(description: "menu configured")
        delegate.configureApplicationMenu()
        DispatchQueue.main.async {
            expectation.fulfill()
        }
        wait(for: [expectation], timeout: 0.5)

        XCTAssertTrue(settingsItem.target === delegate)
        XCTAssertEqual(settingsItem.action, #selector(delegate.openSettings))
    }

    func testConnectionsMenuActionAndLocalizationStrings() {
        let delegate = AppDelegate()
        XCTAssertTrue(delegate.responds(to: #selector(delegate.openConnections)))

        let prevLang = Loc.shared.lang
        defer { Loc.shared.lang = prevLang }

        Loc.shared.lang = "zh-CN"
        XCTAssertEqual(Loc.t("connections.title"), "连接与设备")
        XCTAssertEqual(Loc.t("settings.manageConnections"), "连接与设备")
        XCTAssertEqual(Loc.t("settings.manageConnectionsDescription"), "查看在线设备、管理网络发现与安全配对")
        XCTAssertEqual(Loc.t("settings.openConnections"), "打开")

        Loc.shared.lang = "en"
        XCTAssertEqual(Loc.t("connections.title"), "Devices & Connections")
        XCTAssertEqual(Loc.t("settings.manageConnections"), "Devices & Connections")
        XCTAssertEqual(Loc.t("settings.manageConnectionsDescription"), "View online devices, manage discovery and secure pairing")
        XCTAssertEqual(Loc.t("settings.openConnections"), "Open")
    }
}

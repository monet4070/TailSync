import AppKit
import Foundation
import XCTest
@testable import TailSync

@MainActor
final class WindowLifecycleTests: XCTestCase {
    func testShowHistoryCallsCompletionAfterWindowIsPresented() {
        _ = NSApplication.shared
        let expectation = expectation(description: "history window presented")

        AppDelegate.showHistory { window in
            XCTAssertTrue(window.isVisible)
            window.close()
            expectation.fulfill()
        }

        wait(for: [expectation], timeout: 1)
    }

    func testHistoryWindowPolicyMovesNormalWindowToTheActiveSpace() {
        _ = NSApplication.shared
        let window = NSWindow()

        HistoryWindowPresentationPolicy.configure(window, isPinned: false)

        XCTAssertTrue(window.collectionBehavior.contains(.moveToActiveSpace))
        XCTAssertTrue(window.collectionBehavior.contains(.fullScreenAuxiliary))
        XCTAssertFalse(window.collectionBehavior.contains(.canJoinAllSpaces))
        XCTAssertEqual(window.level, .normal)
    }

    func testHistoryWindowPolicyPinsWindowAboveOtherWindowsAcrossSpaces() {
        _ = NSApplication.shared
        let window = NSWindow()

        HistoryWindowPresentationPolicy.configure(window, isPinned: true)

        XCTAssertTrue(window.collectionBehavior.contains(.canJoinAllSpaces))
        XCTAssertTrue(window.collectionBehavior.contains(.fullScreenAuxiliary))
        XCTAssertFalse(window.collectionBehavior.contains(.moveToActiveSpace))
        XCTAssertEqual(window.level, .floating)
    }

    func testHistoryWindowPinStatePersistsAndUpdatesAttachedWindow() {
        _ = NSApplication.shared
        let suiteName = "TailSync.WindowLifecycleTests.\(UUID().uuidString)"
        let defaults = try! XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }

        let controller = HistoryWindowController(defaults: defaults)
        let window = NSWindow()
        controller.attach(window)

        XCTAssertFalse(controller.isPinned)
        XCTAssertEqual(window.level, .normal)

        controller.togglePinned()

        XCTAssertTrue(controller.isPinned)
        XCTAssertEqual(window.level, .floating)
        XCTAssertTrue(defaults.bool(forKey: HistoryWindowController.isPinnedKey))

        let restored = HistoryWindowController(defaults: defaults)
        XCTAssertTrue(restored.isPinned)
        restored.attach(window)
        XCTAssertEqual(window.level, .floating)
    }

    func testTransientWindowDetachesOwnerAndContentWhenClosed() {
        _ = NSApplication.shared
        let window = NSWindow(contentViewController: NSViewController())
        var controller: TailSyncTransientWindowController?
        var closeCount = 0

        controller = TailSyncTransientWindowController(window: window) {
            closeCount += 1
            controller = nil
        }
        window.close()
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.02))

        XCTAssertEqual(closeCount, 1)
        XCTAssertNil(controller)
        XCTAssertNil(window.contentViewController)
    }

    func testTransientWindowReportsVisibilityChangesOncePerState() {
        _ = NSApplication.shared
        let window = NSWindow(contentViewController: NSViewController())
        var states: [Bool] = []
        let controller = TailSyncTransientWindowController(
            window: window,
            onVisibilityChange: { states.append($0) },
            onClose: {}
        )

        controller.windowDidMiniaturize(Notification(name: NSWindow.didMiniaturizeNotification,
                                                     object: window))
        controller.windowDidMiniaturize(Notification(name: NSWindow.didMiniaturizeNotification,
                                                     object: window))
        controller.windowDidDeminiaturize(Notification(name: NSWindow.didDeminiaturizeNotification,
                                                       object: window))

        XCTAssertEqual(states, [false, true])
    }

    func testHistoryCollectionsUseIndependentVisibilityNotifications() {
        let historyNotification = Notification.Name
            .tailSyncHistoryCollectionVisibilityChanged(for: "all")
        let favoritesNotification = Notification.Name
            .tailSyncHistoryCollectionVisibilityChanged(for: "favorites")

        XCTAssertEqual(historyNotification, .tailSyncHistoryWindowVisibilityChanged)
        XCTAssertEqual(favoritesNotification, .tailSyncFavoritesWindowVisibilityChanged)
        XCTAssertNotEqual(historyNotification, favoritesNotification)
    }

    func testClosingHistoryKeepsFavoritesWindowOpen() {
        _ = NSApplication.shared
        let expectation = expectation(description: "favorites window remains open")

        AppDelegate.showHistory { historyWindow in
            AppDelegate.showFavorites()
            DispatchQueue.main.async {
                guard let favoritesWindow = NSApplication.shared.windows.first(where: {
                    $0.title == "Favorites"
                }) else {
                    XCTFail("favorites window was not presented")
                    expectation.fulfill()
                    return
                }

                XCTAssertTrue(favoritesWindow.isVisible)
                historyWindow.close()
                DispatchQueue.main.async {
                    XCTAssertTrue(favoritesWindow.isVisible)
                    favoritesWindow.close()
                    expectation.fulfill()
                }
            }
        }

        wait(for: [expectation], timeout: 1)
    }

    func testPreviewWindowIsRecreatedAfterClose() {
        _ = NSApplication.shared
        let model = HistoryPreviewViewModel(
            dependencies: HistoryPreviewDependencies(
                load: { id, _ in
                    let data = Data("preview".utf8)
                    return HistoryPreviewData(
                        kind: "text",
                        name: "preview.txt",
                        sizeBytes: Int64(data.count),
                        data: data,
                        entryId: id
                    )
                },
                restore: { _ in }
            )
        )
        let controller = HistoryPreviewWindowController(viewModel: model)
        let request = HistoryPreviewRequest(
            items: [HistoryPreviewItem(
                id: 7,
                batchId: nil,
                batchIndex: nil,
                batchCount: nil,
                category: "text",
                type: "text",
                nameHint: "preview.txt",
                sizeBytes: 7
            )],
            selectedIndex: 0
        )

        XCTAssertFalse(controller.hasAllocatedWindow)
        controller.present(request)
        XCTAssertTrue(controller.hasAllocatedWindow)

        controller.close()
        XCTAssertFalse(controller.hasAllocatedWindow)

        controller.present(request)
        XCTAssertTrue(controller.hasAllocatedWindow)
        controller.shutdown()
        XCTAssertFalse(controller.hasAllocatedWindow)
    }

    func testPreviewLifecycleFollowsOnlyItsActiveCollectionWindow() {
        _ = NSApplication.shared
        let model = HistoryPreviewViewModel(
            dependencies: HistoryPreviewDependencies(
                load: { id, _ in
                    let data = Data("preview".utf8)
                    return HistoryPreviewData(
                        kind: "text",
                        name: "preview.txt",
                        sizeBytes: Int64(data.count),
                        data: data,
                        entryId: id
                    )
                },
                restore: { _ in }
            )
        )
        let controller = HistoryPreviewWindowController(viewModel: model)
        let historyWindow = NSWindow()
        let favoritesWindow = NSWindow()
        controller.registerHostWindow(historyWindow, for: .history)
        controller.registerHostWindow(favoritesWindow, for: .favorites)
        let request = HistoryPreviewRequest(
            items: [HistoryPreviewItem(
                id: 8,
                batchId: nil,
                batchIndex: nil,
                batchCount: nil,
                category: "text",
                type: "text",
                nameHint: "preview.txt",
                sizeBytes: 7
            )],
            selectedIndex: 0
        )

        controller.present(request, owner: .favorites)
        XCTAssertTrue(controller.hasAllocatedWindow)
        XCTAssertTrue(controller.isPreviewVisible(for: .favorites))
        XCTAssertFalse(controller.isPreviewVisible(for: .history))

        controller.registerHostWindow(nil, for: .history)
        controller.close(ifOwnedBy: .history)
        XCTAssertTrue(controller.hasAllocatedWindow)

        controller.close(ifOwnedBy: .favorites)
        XCTAssertFalse(controller.hasAllocatedWindow)
        controller.shutdown()
    }

    func testShowConnectionsPresentsWindowWithCorrectTitleAndDimensions() {
        _ = NSApplication.shared
        AppDelegate.showConnections()
        guard let window = AppDelegate.connectionsWindow else {
            XCTFail("connections window was not created")
            return
        }
        XCTAssertTrue(window.isVisible)
        XCTAssertEqual(window.title, Loc.t("connections.title"))
        XCTAssertEqual(window.minSize.width, 440)
        XCTAssertEqual(window.minSize.height, 500)
        XCTAssertTrue(window.collectionBehavior.contains(.moveToActiveSpace))
        XCTAssertTrue(window.collectionBehavior.contains(.fullScreenAuxiliary))
        XCTAssertFalse(window.collectionBehavior.contains(.canJoinAllSpaces))
        XCTAssertEqual(window.level, .normal)
        window.close()
    }

    func testStandardWindowPolicyDoesNotJoinAllSpaces() {
        _ = NSApplication.shared
        let window = NSWindow()
        window.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        window.level = .floating

        TailSyncWindowPolicy.configure(window)

        XCTAssertFalse(window.isMovableByWindowBackground)
        XCTAssertTrue(window.collectionBehavior.contains(.moveToActiveSpace))
        XCTAssertTrue(window.collectionBehavior.contains(.fullScreenAuxiliary))
        XCTAssertFalse(window.collectionBehavior.contains(.canJoinAllSpaces))
        XCTAssertEqual(window.level, .normal)
    }

    func testShowSettingsDoesNotJoinAllSpaces() {
        _ = NSApplication.shared
        AppDelegate.showSettings()
        guard let window = AppDelegate.settingsWindow else {
            XCTFail("settings window was not created")
            return
        }
        XCTAssertTrue(window.collectionBehavior.contains(.moveToActiveSpace))
        XCTAssertFalse(window.collectionBehavior.contains(.canJoinAllSpaces))
        XCTAssertEqual(window.level, .normal)
        window.close()
    }

    func testPreviewWindowFollowsHostSpacePolicyInsteadOfJoiningAllSpaces() throws {
        _ = NSApplication.shared
        let model = HistoryPreviewViewModel(
            dependencies: HistoryPreviewDependencies(
                load: { id, _ in
                    let data = Data("preview".utf8)
                    return HistoryPreviewData(
                        kind: "text",
                        name: "preview.txt",
                        sizeBytes: Int64(data.count),
                        data: data,
                        entryId: id
                    )
                },
                restore: { _ in }
            )
        )
        let controller = HistoryPreviewWindowController(viewModel: model)
        let hostWindow = NSWindow()
        HistoryWindowPresentationPolicy.configure(hostWindow, isPinned: false)
        controller.registerHostWindow(hostWindow, for: .history)

        let request = HistoryPreviewRequest(
            items: [HistoryPreviewItem(
                id: 9,
                batchId: nil,
                batchIndex: nil,
                batchCount: nil,
                category: "text",
                type: "text",
                nameHint: "preview.txt",
                sizeBytes: 7
            )],
            selectedIndex: 0
        )

        controller.present(request, owner: .history, takeFocus: false)
        let previewWindow = try XCTUnwrap(
            NSApplication.shared.windows.first(where: { $0.title == Loc.t("history.preview.title") && $0.isVisible })
        )
        XCTAssertTrue(previewWindow.collectionBehavior.contains(.moveToActiveSpace))
        XCTAssertFalse(previewWindow.collectionBehavior.contains(.canJoinAllSpaces))
        XCTAssertEqual(previewWindow.level, .normal)

        HistoryWindowPresentationPolicy.configure(hostWindow, isPinned: true)
        controller.syncHostPresentation(for: .history)
        XCTAssertTrue(previewWindow.collectionBehavior.contains(.canJoinAllSpaces))
        XCTAssertFalse(previewWindow.collectionBehavior.contains(.moveToActiveSpace))
        XCTAssertEqual(previewWindow.level, .floating)

        HistoryWindowPresentationPolicy.configure(hostWindow, isPinned: false)
        controller.syncHostPresentation(for: .history)
        XCTAssertTrue(previewWindow.collectionBehavior.contains(.moveToActiveSpace))
        XCTAssertFalse(previewWindow.collectionBehavior.contains(.canJoinAllSpaces))
        XCTAssertEqual(previewWindow.level, .normal)

        controller.shutdown()
    }
}

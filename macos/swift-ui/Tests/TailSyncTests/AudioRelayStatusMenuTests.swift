import AppKit
import XCTest
@testable import TailSync

@MainActor
final class AudioRelayStatusMenuTests: XCTestCase {
    private func status(phase: String = "active", role: String = "receive",
                        session: UInt8 = 1, volume: Double = 0.8, peer: String = "Studio PC") throws -> ApiClient.AudioStatus {
        let object: [String: Any] = [
            "available": true, "phase": phase, "role": role,
            "peer": peer, "session": [UInt8](repeating: session, count: 16),
            "volume": volume,
        ]
        return try JSONDecoder().decode(ApiClient.AudioStatus.self,
                                       from: JSONSerialization.data(withJSONObject: object))
    }

    private func defaults() -> UserDefaults {
        let name = "TailSync.AudioRelayStatusMenuTests.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: name)!
        addTeardownBlock { defaults.removePersistentDomain(forName: name) }
        return defaults
    }

    func testLongDeviceNamesDoNotExpandSendingOrReceivingMenus() throws {
        for role in ["send", "receive"] {
            let model = AudioRelayController(defaults: defaults())
            model.status = try status(role: role, peer: "DESKTOP-V62KRAF-MULTI-DISPLAY-WORKSTATION")
            let section = AudioRelayStatusMenu(model: model)
            let menu = NSMenu()
            menu.addItem(withTitle: "连接与设备", action: nil, keyEquivalent: "")
            section.appendItems(to: menu, chinese: true)
            menu.addItem(withTitle: "退出 TailSync", action: nil, keyEquivalent: "q")
            menu.update()
            XCTAssertLessThanOrEqual(menu.size.width, 200)
            XCTAssertTrue(section.summaryItem.toolTip?.contains("DESKTOP-V62KRAF-MULTI-DISPLAY-WORKSTATION") == true)
        }
    }

    func testVolumeIsAvailableOnlyForAnActiveReceiverAndFailsClosedOnReadError() async throws {
        var requests = 0
        let model = AudioRelayController(request: { _, _ in
            requests += 1
            throw ApiError.serverError("unavailable")
        }, defaults: defaults())
        let section = AudioRelayStatusMenu(model: model)
        section.appendItems(to: NSMenu(), chinese: true)
        for (phase, role, expected) in [("active", "receive", true), ("active", "send", false),
                                         ("awaiting_acceptance", "receive", false), ("idle", "receive", false)] {
            model.status = try status(phase: phase, role: role)
            section.update()
            XCTAssertEqual(section.canAdjustVolume, expected)
            XCTAssertEqual(section.volumeItem.isHidden, !expected)
            XCTAssertEqual(section.volumeView?.slider.isEnabled, expected)
        }
        model.status = try status()
        await section.refresh()
        XCTAssertFalse(section.canAdjustVolume)
        XCTAssertTrue(section.volumeItem.isHidden)
        section.changeVolume(0.3)
        try await Task.sleep(for: .milliseconds(230))
        XCTAssertEqual(requests, 1, "An unreadable session must not accept volume changes")
    }

    func testMenuVolumeUsesTheReceiveSessionAndCoalescesDragging() async throws {
        var changes: [[String: Any]] = []
        let model = AudioRelayController(request: { command, arguments in
            XCTAssertEqual(command, "audio_volume")
            changes.append(arguments)
            return try self.status(volume: arguments["volume"] as! Double)
        }, defaults: defaults())
        model.status = try status()
        let section = AudioRelayStatusMenu(model: model)
        section.appendItems(to: NSMenu(), chinese: false)
        let slider = try XCTUnwrap(section.volumeView?.slider)
        section.changeVolume(0.7)
        section.changeVolume(0.4)
        slider.doubleValue = 0.25
        XCTAssertTrue(slider.sendAction(slider.action, to: slider.target))
        try await Task.sleep(for: .milliseconds(260))
        XCTAssertEqual(changes.count, 1)
        XCTAssertEqual(changes.first?["volume"] as? Double, 0.25)
        XCTAssertEqual(changes.first?["session"] as? [UInt8], [UInt8](repeating: 1, count: 16))
        XCTAssertEqual(model.status?.volume, 0.25)
    }

    func testSessionReplacementCancelsThePreviousMenusPendingVolumeChange() async throws {
        var writes = 0
        let replacement = try status(session: 2, volume: 0.6)
        let model = AudioRelayController(request: { command, _ in
            if command == "audio_volume" { writes += 1 }
            return replacement
        }, defaults: defaults())
        model.status = try status()
        let section = AudioRelayStatusMenu(model: model)
        section.appendItems(to: NSMenu(), chinese: true)
        section.changeVolume(0.2)
        await section.refresh()
        try await Task.sleep(for: .milliseconds(230))
        XCTAssertEqual(writes, 0, "An old drag must never change a replacement session")
        XCTAssertEqual(model.status?.session, replacement.session)
        XCTAssertEqual(model.status?.volume, 0.6)
        XCTAssertEqual(model.volume, 0.6, accuracy: 0.001)
    }
}

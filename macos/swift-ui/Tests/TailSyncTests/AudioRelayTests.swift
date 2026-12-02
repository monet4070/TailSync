import AppKit
import XCTest
@testable import TailSync

@MainActor
final class AudioRelayTests: XCTestCase {
    private func status(_ extra: [String: Any] = [:]) throws -> ApiClient.AudioStatus {
        var object: [String: Any] = ["available": true, "profiles_supported": true, "phase": "idle", "volume": 0.8,
                                     "allowed_interfaces": ["lan", "tailscale", "iroh"], "output_selection_supported": true]
        object.merge(extra) { _, new in new }
        return try JSONDecoder().decode(ApiClient.AudioStatus.self, from: JSONSerialization.data(withJSONObject: object))
    }
    private func peer(_ extra: [String: Any] = [:]) throws -> ApiClient.PeerSnapshot {
        var object: [String: Any] = ["hostname": "PC", "trusted": true, "enabled": true, "routes": [
            ["interface": "lan", "address": "192.168.1.3", "online": true],
            ["interface": "lan", "address": "192.168.1.3", "online": true],
            ["interface": "iroh", "address": "endpoint", "connected": true],
            ["interface": "tailscale", "address": "", "online": true]]]
        object.merge(extra) { _, new in new }
        return try JSONDecoder().decode(ApiClient.PeerSnapshot.self, from: JSONSerialization.data(withJSONObject: object))
    }
    private var emptyPeers: ApiClient.PeersResult { (nil, [], [:], nil, true) }
    private func defaults() -> UserDefaults {
        let name = "TailSync.AudioRelayTests.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: name)!
        addTeardownBlock { defaults.removePersistentDomain(forName: name) }
        return defaults
    }

    func testLiveHealthIsUnavailableForStaleSamplesAndPreflightValues() throws {
        let model=AudioRelayController(defaults:defaults(),preview:"sending")
        let health:[String:Any]=["rtt_ms":19.0,"transport":"iroh_direct","last_media_age_ms":4,"native_underruns":0]
        model.status=try status(["phase":"active","live_health":health,"live_health_age_ms":500])
        XCTAssertEqual(model.currentHealth?.rtt_ms,19)
        model.status=try status(["phase":"active","live_health":health,"live_health_age_ms":3100])
        XCTAssertNil(model.currentHealth)
        model.status=try status(["phase":"idle","live_health":health,"live_health_age_ms":0])
        XCTAssertNil(model.currentHealth)
        model.status=try status(["phase":"active"])
        XCTAssertNil(model.currentHealth)
    }

    func testModeSelectionIsExplicitAndCannotChangeAnActiveSession() async throws {
        var sent: [String:Any] = [:]
        let ready=try status()
        let model=AudioRelayController(request:{_,args in sent=args;return ready},defaults:defaults())
        model.status=ready;model.peers=try [peer()];model.reconcileSelection()
        model.chooseMode(.latency);await model.start()
        XCTAssertEqual(sent["mode"] as? String,"latency")
        model.status=try status(["phase":"active","role":"send","session":[UInt8](repeating:2,count:16)])
        model.chooseMode(.continuity);XCTAssertEqual(model.selectedMode,.latency)
        model.status=try status(["profiles_supported":false]);XCTAssertFalse(model.canStart)
    }
    func testRoutesRequireTrustedEnabledPeerAndAllowedInterfaceAndDeduplicate() throws {
        let peers = try [peer(), peer(["hostname": "Untrusted", "trusted": false]), peer(["hostname": "Disabled", "enabled": false])]
        let routes = AudioRelayRoute.choices(peers: peers, allowed: ["lan", "iroh"])
        XCTAssertEqual(routes.count, 2)
        XCTAssertEqual(routes.map(\.hostname), ["PC", "PC"])
        XCTAssertTrue(routes.allSatisfy(\.online))
        XCTAssertEqual(AudioRelayRoute.choices(peers: peers, allowed: ["lan"]).map(\.interface), ["lan"])
    }

    func testIssuesGiveSpecificRecoveryAndDoNotReportNormalStopsAsFailures() {
        let cases: [(String, AudioRelayIssue.Kind)] = [
            ("selected audio output device is unavailable", .output),
            ("native audio permission or device initialization timed out", .capture),
            ("audio request expired", .approval),
            ("update the bundled native audio adapter for output device selection", .compatibility),
            ("peer is not paired", .pairing), ("media connection closed", .network)]
        for (raw, kind) in cases {
            let issue = AudioRelayIssue.from(raw)
            XCTAssertEqual(issue?.kind, kind, raw)
            XCTAssertFalse(issue?.recovery(chinese: true).isEmpty ?? true)
        }
        for normal in ["stopped", "Network evaluation passed", "audio request declined", "peer stopped audio"] {
            XCTAssertNil(AudioRelayIssue.from(normal))
        }
    }

    func testActiveAssessmentIsBoundToActualRouteAndExpiredCheckDoesNotBlockStop() throws {
        let model = AudioRelayController(defaults: defaults(), preview: "receiving")
        var network: [String: Any] = ["hostname": "Studio PC", "interface": "lan", "address": "192.168.1.28",
                                    "phase": "expired", "issues": [], "transport": "lan", "valid_for_seconds": 0]
        let unrelated: [String: Any] = ["hostname": "Studio PC", "interface": "tailscale", "address": "100.80.20.4",
                                       "phase": "ready", "issues": [], "transport": "tailscale", "valid_for_seconds": 20]
        model.status = try status(["phase": "active", "role": "receive", "peer": "Studio PC",
                                   "session": [UInt8](repeating: 1, count: 16), "active_interface": "lan", "active_address": "192.168.1.28", "networks": [unrelated, network]])
        XCTAssertEqual(model.assessment?.phase, "expired")
        XCTAssertFalse(model.canStart)
        XCTAssertNotNil(model.status?.session)
        network["phase"] = "ready"
        model.status = try status(["networks": [network]])
        XCTAssertTrue(model.canStart)
    }


    func testSendingNeedsNoManualCheckAndExpiredResultsDoNotPreventNewRequest() async throws {
        var calls: [String] = []
        let pending = try status(["phase": "awaiting_remote_acceptance", "role": "send", "session": [UInt8](repeating: 3, count: 16)])
        let model = AudioRelayController(request: { command, _ in calls.append(command); return pending }, defaults: defaults())
        model.peers = try [peer()]
        for phase in ["unknown", "expired", "rejected"] {
            let networks: [[String: Any]] = phase == "unknown" ? [] : [["hostname": "PC", "interface": "lan", "address": "192.168.1.3", "phase": phase, "issues": [], "transport": "lan", "valid_for_seconds": 0]]
            model.status = try status(["networks": networks]); model.reconcileSelection()
            XCTAssertTrue(model.canStart)
            await model.start()
            XCTAssertEqual(model.status?.phase, "awaiting_remote_acceptance")
        }
        XCTAssertEqual(calls, ["audio_start", "audio_start", "audio_start"])
    }

    func testOldStatusAndUnknownMetricsRemainUnknown() throws {
        let next = try status(["networks": [["hostname": "PC", "interface": "lan", "address": "192.168.1.3",
                                             "phase": "rejected", "issues": ["no_media_path"], "transport": "lan", "valid_for_seconds": 0,
                                             "report": ["loss_percent": 100, "longest_loss_ms": 5000]]]])
        XCTAssertNil(next.networks?.first?.report?.rtt_p95_ms)
        XCTAssertNil(next.networks?.first?.report?.jitter_p95_ms)
        XCTAssertNil(next.output_device_uid)
    }

    func testPreviewRouteCheckFollowsSelectedTransportWithoutCallingBackend() async {
        let model = AudioRelayController(request: { _, _ in
            XCTFail("UI preview must not call the backend")
            throw ApiError.invalidJson
        }, defaults: defaults(), preview: "ready")
        for interface in ["tailscale", "iroh", "lan"] {
            model.chooseInterface(interface)
            XCTAssertTrue(model.canStart)
            await model.evaluate()
            XCTAssertEqual(model.assessment?.interface, interface)
            XCTAssertTrue(model.canStart)
        }
    }

    func testPeerReadFailurePersistsAcrossStatusOnlyRefreshUntilPeerReadSucceeds() async throws {
        let next = try status()
        var success = false
        let model = AudioRelayController(request: { _, _ in next }, peerLoader: {
            success ? self.emptyPeers : (nil, [], [:], "peer listing failed", false)
        }, defaults: defaults())
        await model.refresh()
        XCTAssertEqual(model.readIssue?.raw, "peer listing failed")
        await model.refresh(peers: false)
        XCTAssertNotNil(model.readIssue)
        success = true
        await model.refresh()
        XCTAssertNil(model.readIssue)
    }

    func testDelayedStatusCannotOverwriteSuccessfulOutputSelection() async throws {
        let old = try status()
        let selected = try status(["output_device_uid": "headphones"])
        var pending: CheckedContinuation<ApiClient.AudioStatus, Never>?
        let model = AudioRelayController(request: { command, _ in
            if command == "audio_status" { return await withCheckedContinuation { pending = $0 } }
            return selected
        }, peerLoader: { self.emptyPeers }, defaults: defaults())
        model.status = old
        let refresh = Task { await model.refresh(peers: false) }
        while pending == nil { await Task.yield() }
        await model.chooseOutput("headphones")
        pending?.resume(returning: old)
        await refresh.value
        XCTAssertEqual(model.outputUID, "headphones")
    }

    func testAcceptCarriesInitialVolumeAtomicallyAndKeepsFailurePending() async throws {
        let pending = try status(["phase": "awaiting_acceptance", "role": "receive", "session": [UInt8](repeating: 1, count: 16)])
        var calls: [String] = []
        var fail = false
        let model = AudioRelayController(request: { command, args in
            calls.append(command)
            if command == "audio_accept" {
                XCTAssertEqual(args["volume"] as? Double, 0.35)
                if fail { throw ApiError.serverError("audio volume failed") }
            }
            return pending
        }, defaults: defaults())
        model.status = pending; model.volume = 0.35
        await model.accept()
        XCTAssertEqual(calls, ["audio_accept"])
        calls = []; fail = true
        await model.accept()
        XCTAssertEqual(calls, ["audio_accept"])
        XCTAssertNotNil(model.actionIssue)
    }

    func testFailedOutputSelectionDoesNotClaimNewDeviceAndDismissedErrorCanReappear() async throws {
        var next = try status(["reason": "selected audio output device is unavailable"])
        let model = AudioRelayController(request: { command, _ in
            if command == "audio_output" { throw ApiError.serverError("selected audio output device is unavailable") }
            return next
        }, peerLoader: { self.emptyPeers }, defaults: defaults())
        await model.refresh()
        await model.chooseOutput("missing")
        XCTAssertEqual(model.outputUID, "")
        XCTAssertEqual(model.issue?.kind, .output)
        model.dismissIssue()
        await model.refresh()
        XCTAssertNil(model.issue)
        next = try status()
        await model.refresh()
        next = try status(["reason": "selected audio output device is unavailable"])
        await model.refresh()
        XCTAssertEqual(model.issue?.kind, .output)
    }

    func testConcurrentActionsAreCoalesced() async throws {
        let next = try status()
        var calls = 0
        var pending: CheckedContinuation<ApiClient.AudioStatus, Never>?
        let model = AudioRelayController(request: { _, _ in
            calls += 1
            return await withCheckedContinuation { pending = $0 }
        }, defaults: defaults())
        model.status = next; model.peers = try [peer()]; model.reconcileSelection()
        let first = Task { await model.evaluate() }
        while pending == nil { await Task.yield() }
        await model.evaluate()
        XCTAssertEqual(calls, 1)
        pending?.resume(returning: next)
        await first.value
        XCTAssertFalse(model.busy)
    }

    func testAudioHasAnIndependentReusableWindowAndClosesCleanly() async throws {
        _ = NSApplication.shared
        AppDelegate.showAudio(controller: AudioRelayController(defaults: defaults(), preview: "ready"))
        let window = try XCTUnwrap(AppDelegate.audioWC?.window)
        XCTAssertTrue(window.isVisible)
        XCTAssertTrue(window.collectionBehavior.contains(.moveToActiveSpace))
        XCTAssertTrue(window.collectionBehavior.contains(.fullScreenAuxiliary))
        XCTAssertFalse(window.collectionBehavior.contains(.canJoinAllSpaces))
        XCTAssertEqual(window.level, .normal)
        AppDelegate.showAudio()
        XCTAssertTrue(AppDelegate.audioWC?.window === window)
        XCTAssertFalse(AppDelegate.connectionsWindow === window)
        window.close()
        try await Task.sleep(for: .milliseconds(30))
        XCTAssertNil(AppDelegate.audioWC)
        XCTAssertNil(window.contentViewController)
    }

    func testIncomingAudioRequestTrackerDeduplicatesPendingSessions() throws {
        var tracker = IncomingAudioRequestTracker()
        let firstSession = [UInt8](repeating: 7, count: 16)
        let secondSession = [UInt8](repeating: 8, count: 16)

        XCTAssertFalse(tracker.shouldPresentAudioWindow(for: nil))
        XCTAssertFalse(tracker.shouldPresentAudioWindow(for: try status(["phase": "idle"])))
        XCTAssertFalse(tracker.shouldPresentAudioWindow(for: try status([
            "phase": "active",
            "role": "receive",
            "session": firstSession,
        ])))

        let pendingFirst = try status([
            "phase": "awaiting_acceptance",
            "role": "receive",
            "session": firstSession,
        ])
        XCTAssertTrue(tracker.shouldPresentAudioWindow(for: pendingFirst))
        XCTAssertFalse(tracker.shouldPresentAudioWindow(for: pendingFirst))

        let pendingSecond = try status([
            "phase": "awaiting_acceptance",
            "role": "receive",
            "session": secondSession,
        ])
        XCTAssertTrue(tracker.shouldPresentAudioWindow(for: pendingSecond))
        XCTAssertFalse(tracker.shouldPresentAudioWindow(for: pendingSecond))
    }

    func testAudioStartsCompactAndRestoresTheUsersSizeAfterClosing() throws {
        _ = NSApplication.shared
        let frameName = "TailSync.AudioRelayTests.\(UUID().uuidString)"
        defer { NSWindow.removeFrame(usingName: frameName) }
        AppDelegate.showAudio(controller: AudioRelayController(defaults: defaults(), preview: "iroh-only"), frameAutosaveName: frameName)
        let first = try XCTUnwrap(AppDelegate.audioWC?.window)
        XCTAssertEqual(first.frame.width, 430, accuracy: 1)
        // Leave room for mode, live health and the diagnostic report footer.
        XCTAssertLessThanOrEqual(first.frame.height, 635)
        XCTAssertEqual(first.minSize.width, 400)
        first.setFrameAutosaveName("")
        first.setContentSize(NSSize(width: 465, height: 550))
        let resized = first.frame.size
        first.close()
        XCTAssertNil(AppDelegate.audioWC)
        let saved = NSWindow(contentRect: .zero, styleMask: [.titled, .resizable], backing: .buffered, defer: false)
        XCTAssertTrue(saved.setFrameUsingName(frameName))
        XCTAssertEqual(saved.frame.width, resized.width, accuracy: 1)
        XCTAssertEqual(saved.frame.height, resized.height, accuracy: 1)
        AppDelegate.showAudio(controller: AudioRelayController(defaults: defaults(), preview: "iroh-only"), frameAutosaveName: frameName)
        let restored = try XCTUnwrap(AppDelegate.audioWC?.window)
        defer { restored.close() }
        XCTAssertEqual(restored.frame.width, resized.width, accuracy: 1)
        XCTAssertEqual(restored.frame.height, resized.height, accuracy: 1)
    }

    func testExperimentalModesRenderInCompactWindow() async throws {
        _ = NSApplication.shared
        let directory = ProcessInfo.processInfo.environment["TAILSYNC_AUDIO_UI_EVIDENCE"].map { URL(fileURLWithPath: $0) }
        if let directory { try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true) }
        for mode in [AudioRelayMode.latency, .continuity] {
            for scenario in ["ready", "incoming", "receiving"] {
                let model = AudioRelayController(defaults: defaults(), preview: "ready")
                model.chooseMode(mode); model.setPreview(scenario)
                let frameName = "TailSync.AudioRelayTests.\(UUID().uuidString)"
                AppDelegate.showAudio(controller: model, frameAutosaveName: frameName)
                let window = try XCTUnwrap(AppDelegate.audioWC?.window)
                for dark in [false, true] {
                    window.appearance = NSAppearance(named: dark ? .darkAqua : .aqua)
                    try await Task.sleep(for: .milliseconds(80))
                    let view = try XCTUnwrap(window.contentView)
                    view.layoutSubtreeIfNeeded()
                    XCTAssertEqual(window.frame.width, 430, accuracy: 1)
                    XCTAssertEqual(model.status?.requested_profile?.mode, scenario == "ready" ? nil : mode)
                    let bitmap = try XCTUnwrap(view.bitmapImageRepForCachingDisplay(in: view.bounds))
                    view.cacheDisplay(in: view.bounds, to: bitmap)
                    XCTAssertGreaterThan(bitmap.pixelsWide, 0)
                    if let directory {
                        let data = try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
                        try data.write(to: directory.appendingPathComponent("\(mode.rawValue)-\(scenario)-\(dark ? "dark" : "light").png"))
                    }
                }
                window.close()
                try await Task.sleep(for: .milliseconds(30))
                NSWindow.removeFrame(usingName: frameName)
            }
        }
    }
}

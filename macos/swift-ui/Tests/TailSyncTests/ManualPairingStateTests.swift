import Foundation
import XCTest
@testable import TailSync

final class ManualPairingStateTests: XCTestCase {
    private func makeStatus(
        phase: String = "verification",
        enabled: Bool = true,
        peer: (hostname: String, code: String, fingerprint: String, sessionID: UInt64?)? = nil
    ) throws -> ApiClient.PairingStatus {
        var data: [String: Any] = [
            "pairing_enabled": enabled,
            "phase": phase,
            "remaining_seconds": 60,
            "failed_attempts": 0,
            "max_failures": 5,
        ]
        if let peer {
            var peerObj: [String: Any] = [
                "hostname": peer.hostname,
                "address": "192.168.1.10",
                "fingerprint": peer.fingerprint,
                "verification_code": peer.code,
                "local_confirmed": false,
                "remote_confirmed": false,
            ]
            if let sid = peer.sessionID {
                peerObj["session_id"] = sid
            }
            data["peer"] = peerObj
        }
        let encoded = try JSONSerialization.data(withJSONObject: data)
        return try JSONDecoder().decode(ApiClient.PairingStatus.self, from: encoded)
    }

    func testNormalManualLanSuccessEntersVerificationAndBindsSessionID() throws {
        var state = ManualPairingState()
        let attemptID = "b7aa2fdf-0681-46b1-988f-d0e3b7c93ca1"
        state.beginStart(attemptID: attemptID)
        XCTAssertTrue(state.pending)
        XCTAssertEqual(state.cancelTarget(status: nil), .manualAttempt(attemptID))

        let status = try makeStatus(
            phase: "verification",
            peer: (hostname: "PeerA", code: "123456", fingerprint: "fp-a", sessionID: 7)
        )
        let outcome = state.resolveStart(attemptID: attemptID, status: status)
        XCTAssertEqual(outcome, .apply(showSheet: true))
        XCTAssertFalse(state.pending)
        XCTAssertFalse(state.cancelling)
        XCTAssertEqual(state.boundSessionID, 7)
        XCTAssertEqual(state.cancelTarget(status: status), .session(7))
    }

    func testStartFailureDuringInFlightCancelFollowedByCancelFailureRecoversIdle() throws {
        var state = ManualPairingState()
        let attemptID = "b7aa2fdf-0681-46b1-988f-d0e3b7c93ca1"
        state.beginStart(attemptID: attemptID)
        XCTAssertEqual(state.beginManualCancel(), attemptID)
        XCTAssertTrue(state.cancelling)

        // Start fails while cancel is still in flight: pending must clear immediately.
        XCTAssertEqual(state.failStart(attemptID: attemptID), .deferredWhileCancelling)
        XCTAssertFalse(state.pending)
        XCTAssertTrue(state.cancelling)

        // Cancel then fails too: must recover to idle (never stuck in pending/cancelling).
        let cancelOutcome = state.failManualCancel(attemptID: attemptID, currentStatus: nil)
        XCTAssertEqual(cancelOutcome, .recoveredIdle)
        XCTAssertFalse(state.pending)
        XCTAssertFalse(state.cancelling)
        XCTAssertNil(state.attemptID)
    }

    func testCancelFailureWhileStartStillInFlightKeepsPendingAndAllowsLaterVerification() throws {
        var state = ManualPairingState()
        let attemptID = "b7aa2fdf-0681-46b1-988f-d0e3b7c93ca1"
        state.beginStart(attemptID: attemptID)
        XCTAssertEqual(state.beginManualCancel(), attemptID)

        // Cancel fails before start settles -> remain pending so user can retry or wait.
        XCTAssertEqual(state.failManualCancel(attemptID: attemptID, currentStatus: nil), .stillPending)
        XCTAssertTrue(state.pending)
        XCTAssertFalse(state.cancelling)
        XCTAssertEqual(state.attemptID, attemptID)

        // Start later succeeds -> enters verification cleanly.
        let status = try makeStatus(
            phase: "verification",
            peer: (hostname: "PeerA", code: "654321", fingerprint: "fp-a", sessionID: 9)
        )
        XCTAssertEqual(state.resolveStart(attemptID: attemptID, status: status), .apply(showSheet: true))
        XCTAssertFalse(state.pending)
        XCTAssertEqual(state.cancelTarget(status: status), .session(9))
    }

    func testStartSuccessDuringInFlightCancelFollowedByCancelFailureRestoresVerificationSheet() throws {
        var state = ManualPairingState()
        let attemptID = "b7aa2fdf-0681-46b1-988f-d0e3b7c93ca1"
        state.beginStart(attemptID: attemptID)
        XCTAssertEqual(state.beginManualCancel(), attemptID)

        let status = try makeStatus(
            phase: "verification",
            peer: (hostname: "PeerA", code: "112233", fingerprint: "fp-a", sessionID: 11)
        )
        XCTAssertEqual(state.resolveStart(attemptID: attemptID, status: status), .deferredWhileCancelling)
        XCTAssertFalse(state.pending)

        XCTAssertEqual(
            state.failManualCancel(attemptID: attemptID, currentStatus: status),
            .restoreVerificationSheet
        )
        XCTAssertFalse(state.cancelling)
        XCTAssertEqual(state.cancelTarget(status: status), .session(11))
    }

    func testReplacedSessionClearsOldAttemptIDAndNeverFallsBackToGlobalCancel() throws {
        var state = ManualPairingState()
        let attemptID = "b7aa2fdf-0681-46b1-988f-d0e3b7c93ca1"
        state.beginStart(attemptID: attemptID)
        let first = try makeStatus(
            phase: "verification",
            peer: (hostname: "PeerA", code: "111111", fingerprint: "fp-a", sessionID: 1)
        )
        XCTAssertEqual(state.resolveStart(attemptID: attemptID, status: first), .apply(showSheet: true))
        XCTAssertEqual(state.cancelTarget(status: first), .session(1))

        // Poll delivers replacement session #2.
        let replaced = try makeStatus(
            phase: "verification",
            peer: (hostname: "PeerB", code: "222222", fingerprint: "fp-b", sessionID: 2)
        )
        state.reconcile(status: replaced)
        XCTAssertNil(state.attemptID)
        XCTAssertEqual(state.boundSessionID, 2)
        XCTAssertEqual(state.cancelTarget(status: replaced), .session(2))
    }

    func testStaleAttemptCompletionsAreIgnored() throws {
        var state = ManualPairingState()
        let firstID = "b7aa2fdf-0681-46b1-988f-d0e3b7c93ca1"
        let secondID = "d085b67d-0f8a-49e6-b2a7-0a57b2fbc550"
        state.beginStart(attemptID: firstID)
        XCTAssertEqual(state.beginManualCancel(), firstID)
        let cancelled = try makeStatus(phase: "cancelled", enabled: false)
        XCTAssertEqual(state.resolveManualCancel(attemptID: firstID, status: cancelled), .closed)

        state.beginStart(attemptID: secondID)
        XCTAssertEqual(state.failStart(attemptID: firstID), .ignored)
        XCTAssertEqual(state.resolveStart(attemptID: firstID, status: cancelled), .ignored)
        XCTAssertTrue(state.pending)
        XCTAssertEqual(state.attemptID, secondID)
    }
}

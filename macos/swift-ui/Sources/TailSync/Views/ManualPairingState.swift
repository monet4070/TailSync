import Foundation

enum PairingCancelTarget: Equatable {
    case session(UInt64)
    case manualAttempt(String)
    case global
}

/// Pure state machine coordinating manual LAN pairing attempt lifecycles and
/// verification-session cancel binding so async start/cancel races recover
/// cleanly and replaced sessions never reuse stale attempt IDs or fall back
/// to a global cancel.
struct ManualPairingState {
    enum StartSuccessOutcome: Equatable {
        case ignored
        case deferredWhileCancelling
        case apply(showSheet: Bool)
    }

    enum StartFailureOutcome: Equatable {
        case ignored
        case deferredWhileCancelling
        case reportFailure
    }

    enum CancelSuccessOutcome: Equatable {
        case ignored
        case closed
        case keepActiveSession
    }

    enum CancelFailureOutcome: Equatable {
        case ignored
        case stillPending
        case restoreVerificationSheet
        case recoveredIdle
    }

    private(set) var attemptID: String?
    private(set) var pending = false
    private(set) var cancelling = false
    private(set) var revision = 0
    private(set) var boundSessionID: UInt64?
    private(set) var manualSessionID: UInt64?
    private(set) var manualSessionKey: String?

    static func isActiveVerification(_ status: ApiClient.PairingStatus?) -> Bool {
        guard let status, status.peer != nil else { return false }
        return ["verification", "waiting_for_peer", "finalizing"].contains(status.phase)
    }

    private static func sessionKey(_ peer: ApiClient.PairingPeerStatus) -> String {
        "\(peer.fingerprint)|\(peer.verification_code)|\(peer.address)"
    }

    mutating func beginStart(attemptID: String) {
        revision += 1
        self.attemptID = attemptID
        pending = true
        cancelling = false
        manualSessionID = nil
        manualSessionKey = nil
    }

    mutating func resolveStart(
        attemptID: String,
        status: ApiClient.PairingStatus
    ) -> StartSuccessOutcome {
        guard self.attemptID == attemptID else { return .ignored }
        pending = false
        if let peer = status.peer {
            boundSessionID = peer.session_id
            manualSessionID = peer.session_id
            manualSessionKey = Self.sessionKey(peer)
        } else {
            self.attemptID = nil
            boundSessionID = nil
            manualSessionID = nil
            manualSessionKey = nil
        }
        if cancelling {
            return .deferredWhileCancelling
        }
        return .apply(showSheet: status.peer != nil)
    }

    mutating func failStart(attemptID: String) -> StartFailureOutcome {
        guard self.attemptID == attemptID else { return .ignored }
        pending = false
        manualSessionID = nil
        manualSessionKey = nil
        boundSessionID = nil
        if cancelling {
            return .deferredWhileCancelling
        }
        self.attemptID = nil
        return .reportFailure
    }

    mutating func beginManualCancel() -> String? {
        guard let attemptID, !cancelling else { return nil }
        cancelling = true
        revision += 1
        return attemptID
    }

    mutating func resolveManualCancel(
        attemptID: String,
        status: ApiClient.PairingStatus
    ) -> CancelSuccessOutcome {
        guard self.attemptID == attemptID else { return .ignored }
        cancelling = false
        pending = false
        self.attemptID = nil
        manualSessionID = nil
        manualSessionKey = nil
        reconcile(status: status)
        return Self.isActiveVerification(status) ? .keepActiveSession : .closed
    }

    mutating func failManualCancel(
        attemptID: String,
        currentStatus: ApiClient.PairingStatus?
    ) -> CancelFailureOutcome {
        guard self.attemptID == attemptID else { return .ignored }
        cancelling = false
        if pending {
            return .stillPending
        }
        if let currentStatus, Self.isActiveVerification(currentStatus) {
            reconcile(status: currentStatus)
            return .restoreVerificationSheet
        }
        self.attemptID = nil
        manualSessionID = nil
        manualSessionKey = nil
        boundSessionID = nil
        return .recoveredIdle
    }

    mutating func reconcile(status: ApiClient.PairingStatus) {
        if let peer = status.peer {
            let newSessionID = peer.session_id
            let newKey = Self.sessionKey(peer)
            boundSessionID = newSessionID
            if !pending, attemptID != nil {
                let sessionReplaced =
                    (manualSessionID != nil && newSessionID != manualSessionID)
                    || (manualSessionID == nil && newSessionID != nil)
                    || (manualSessionKey != nil && newKey != manualSessionKey)
                if sessionReplaced {
                    attemptID = nil
                    manualSessionID = nil
                    manualSessionKey = nil
                }
            }
        } else {
            boundSessionID = nil
            if !pending, !cancelling {
                attemptID = nil
                manualSessionID = nil
                manualSessionKey = nil
            }
        }
    }

    func cancelTarget(status: ApiClient.PairingStatus?) -> PairingCancelTarget {
        if pending, let attemptID {
            return .manualAttempt(attemptID)
        }
        if let sessionID = status?.peer?.session_id ?? boundSessionID {
            return .session(sessionID)
        }
        if !pending, let attemptID, status?.peer != nil {
            return .manualAttempt(attemptID)
        }
        return .global
    }
}

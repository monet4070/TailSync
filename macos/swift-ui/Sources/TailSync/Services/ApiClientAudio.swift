import Foundation

enum AudioRelayMode: String, CaseIterable, Codable {
    case compatibility, latency, continuity
}

extension ApiClient {
    struct AudioPlaybackProfile: Decodable, Equatable {
        let version: Int
        let mode: AudioRelayMode
        let network_wait_ms: Int
        let jitter_capacity_frames: Int
        let pcm_target_ms: Int
        let max_callback_frames: Int
        var valid: Bool {
            let expected: (Int,Int,Int,Int)
            switch mode { case .compatibility: expected=(30,8,20,3840); case .latency: expected=(20,8,20,1440); case .continuity: expected=(80,16,40,2048) }
            return version == 1 && network_wait_ms == expected.0 && jitter_capacity_frames == expected.1 && pcm_target_ms == expected.2 && max_callback_frames == expected.3
        }
    }
    struct AudioNetworkReport: Decodable, Equatable {
        let loss_percent: Double
        let longest_loss_ms: UInt64
        let rtt_p95_ms: Double?
        let jitter_p95_ms: Double?
    }
    struct AudioNetworkAssessment: Decodable, Equatable {
        let measured_at_ms: UInt64?
        let profile: AudioPlaybackProfile?
        let hostname: String
        let interface: String
        let address: String
        let phase: String
        let reason: String?
        let report: AudioNetworkReport?
        let issues: [String]
        let transport: String
        let valid_for_seconds: UInt64
        let invalidation: String?
    }
    struct AudioStats: Decodable, Equatable {
        let received: UInt64
        let lost: UInt64
        let underruns: UInt64
        let scheduler_skipped: UInt64?
    }
    struct AudioStatus: Decodable, Equatable {
        let diagnostics_supported: Bool?
        let diagnostics_storage_degraded: Bool?
        let live_health: AudioLiveHealth?
        let live_health_age_ms: UInt64?
        let available: Bool
        let phase: String
        let peer: String?
        let role: String?
        let session: [UInt8]?
        let volume: Float
        let reason: String?
        let networks: [AudioNetworkAssessment]?
        let allowed_interfaces: [String]?
        let output_selection_supported: Bool?
        let output_device_uid: String?
        let active_interface: String?
        let active_address: String?
        let active_transport: String?
        let stats: AudioStats?
        let profiles_supported: Bool?
        let requested_profile: AudioPlaybackProfile?
        let active_profile: AudioPlaybackProfile?
        let profile_compatibility: String?

        var pending: Bool { phase == "awaiting_acceptance" && session?.count == 16 }
        var idle: Bool { phase == "idle" }
    }

    struct AudioLiveHealth: Decodable, Equatable {
        let rtt_ms: Double?
        let transport: String
        let last_media_age_ms: UInt64
        let native_underruns: UInt64
    }
    struct AudioReportEntry: Decodable {
        let report_id: String
        let started_ms: UInt64
        let ended_ms: UInt64?
        let code: String
        let role: String
    }
    struct AudioReportList: Decodable { let reports: [AudioReportEntry]; let storage_degraded: Bool }
    struct AudioReportExport: Decodable { let report_id: String; let filename: String; let markdown: String }
    func audioReportList() async throws -> AudioReportList { try await audioDiagnosticRequest("audio_reports", arguments: [:]) }
    func audioReportExport(_ id: String?) async throws -> AudioReportExport {
        try await audioDiagnosticRequest("audio_export_report", arguments: id.map { ["report_id":$0] } ?? [:])
    }
    private func audioDiagnosticRequest<T: Decodable>(_ command:String, arguments:[String:Any]) async throws -> T {
        let response=try await request(["cmd":command,"audio":arguments])
        guard response["ok"] as? Bool == true, let data=response["data"] else { throw ApiError.serverError(response["error"] as? String ?? "Audio diagnostics unavailable") }
        return try JSONDecoder().decode(T.self,from:JSONSerialization.data(withJSONObject:data))
    }

    func audio(_ command: String = "audio_status", arguments: [String: Any] = [:]) async throws -> AudioStatus {
        let response = try await request(["cmd": command, "audio": arguments])
        guard response["ok"] as? Bool == true else {
            throw ApiError.serverError(response["error"] as? String ?? "Audio request failed")
        }
        guard let object = response["data"] else { throw ApiError.invalidJson }
        let status = try JSONDecoder().decode(AudioStatus.self, from: JSONSerialization.data(withJSONObject: object))
        guard status.volume.isFinite, (0...1).contains(status.volume),
              status.session == nil || status.session?.count == 16,
              [status.requested_profile,status.active_profile].compactMap({$0}).allSatisfy({$0.valid}),
              status.active_profile == nil || status.active_profile == status.requested_profile else { throw ApiError.invalidJson }
        return status
    }
}

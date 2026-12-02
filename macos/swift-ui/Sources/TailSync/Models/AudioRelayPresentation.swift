import Foundation

struct AudioRelayRoute: Identifiable, Equatable {
    let hostname: String
    let interface: String
    let address: String
    let online: Bool
    var id: String { hostname + "|" + interface + "|" + address }

    static func choices(peers: [ApiClient.PeerSnapshot], allowed: [String]) -> [Self] {
        var seen = Set<String>()
        return peers.filter { $0.trusted && $0.enabled }.flatMap { peer in
            peer.routes.filter { allowed.contains($0.interface) && !$0.address.isEmpty }
                .map { Self(hostname: peer.hostname, interface: $0.interface, address: $0.address, online: $0.online || $0.connected) }
        }.filter { seen.insert($0.id).inserted }
    }
}

struct AudioRelayIssue: Equatable {
    enum Kind { case service, capture, output, network, approval, compatibility, mode, pairing, other }
    let kind: Kind
    let raw: String

    static func from(_ reason: String?) -> Self? {
        guard let reason, !reason.isEmpty else { return nil }
        let value = reason.lowercased()
        if ["stopped", "network evaluation passed", "audio session cancelled", "audio session ended", "audio request declined", "peer stopped audio"].contains(value) { return nil }
        let kind: Kind
        if value.contains("callback exceeds") || value.contains("both apps must be updated for this audio mode") { kind = .mode }
        else if value.contains("update") || value.contains("unsupported") || value.contains("worker is unavailable") || value.contains("protocol") { kind = .compatibility }
        else if value.contains("selected audio output") || value.contains("audio device changed") || value.contains("default output") || value.contains("output device") { kind = .output }
        else if value.contains("permission") || value.contains("cannot open native audio") || value.contains("no pcm") { kind = .capture }
        else if value.contains("acceptance timed out") || value.contains("request expired") || value.contains("request rejected") || value.contains("request not accepted") { kind = .approval }
        else if value.contains("paired") || value.contains("authorized") || value.contains("identity") { kind = .pairing }
        else if value.contains("network") || value.contains("media path") || value.contains("connection") || value.contains("heartbeat") || value.contains("timed out") { kind = .network }
        else { kind = .other }
        return Self(kind: kind, raw: reason)
    }

    func title(chinese: Bool) -> String {
        switch kind {
        case .service: return chinese ? "暂时无法连接本机服务" : "Local service unavailable"
        case .capture: return chinese ? "无法打开系统声音" : "System audio could not open"
        case .output: return chinese ? "输出设备不可用" : "Output device unavailable"
        case .network: return chinese ? "声音连接遇到问题" : "Audio connection interrupted"
        case .approval: return chinese ? "对方尚未接受接力" : "The request was not accepted"
        case .mode: return chinese ? "此播放模式暂不可用" : "Playback mode unavailable"
        case .compatibility: return chinese ? "声音组件需要更新" : "Audio components need updating"
        case .pairing: return chinese ? "请检查设备配对" : "Check device pairing"
        case .other: return chinese ? "本次操作未完成" : "The action could not finish"
        }
    }
    func recovery(chinese: Bool) -> String {
        switch kind {
        case .service: return chinese ? "确认 TailSync 正在运行，然后重试。" : "Check that TailSync is running, then retry."
        case .capture: return chinese ? "在系统设置中允许 TailSync 的系统音频录制，并检查当前音频设备。" : "Allow TailSync system audio capture in System Settings and check the audio device."
        case .output: return chinese ? "重新连接耳机或选择可用输出设备，再开始接力。" : "Reconnect the device or select another output before restarting."
        case .network: return chinese ? "确认两端在线，重新检测当前链路；不达标时可选择其他链路。" : "Check both devices are online, then check this route or choose another."
        case .approval: return chinese ? "请对方打开「声音接力」，准备好接收后再发送。" : "Ask the other device to open Audio Relay before sending again."
        case .mode: return chinese ? "更新双方安装包，或停止后显式选择兼容基线；输出周期过大时可换输出或连续性模式。" : "Update both apps or explicitly choose the compatibility baseline after stopping; for a large output callback, choose another output or continuity mode."
        case .compatibility: return chinese ? "更新完整安装包，确保后台、声音组件和界面来自同一版本。" : "Update the complete app so the service, audio worker and interface match."
        case .pairing: return chinese ? "在「连接与设备」中确认对端已配对且已启用。" : "Check that the peer is paired and enabled in Devices & Connections."
        case .other: return chinese ? "重试本次操作；若仍失败，可展开详细信息排查。" : "Retry the action. Expand the details if it keeps failing."
        }
    }
}

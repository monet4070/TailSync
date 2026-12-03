import SwiftUI
import AppKit
import UniformTypeIdentifiers

@MainActor
final class AudioRelayController: ObservableObject {
    typealias Request = (String, [String: Any]) async throws -> ApiClient.AudioStatus
    @Published var status: ApiClient.AudioStatus?
    @Published var peers: [ApiClient.PeerSnapshot] = []
    @Published var selectedPeer = ""
    @Published private(set) var selectedMode: AudioRelayMode = .compatibility
    @Published var selectedRouteID = ""
    @Published var outputUID = ""
    @Published var outputs: [AudioOutputDevice] = []
    @Published var volume: Double
    @Published var editingVolume = false
    @Published private(set) var busy = false
    @Published private(set) var loading = true
    @Published private var statusReadIssue: AudioRelayIssue?
    @Published private var peerReadIssue: AudioRelayIssue?
    @Published private var dismissedReason: String?
    @Published var actionIssue: AudioRelayIssue?
    @Published private(set) var previewScenario: String?
    @Published private(set) var exportingReport = false
    @Published var reportMessage: String?
    private let request: Request
    private let peerLoader: () async -> ApiClient.PeersResult
    private let defaults: UserDefaults
    private var volumeTask: Task<Void, Never>?
    private var volumeRevision = 0
    private var refreshInFlight = false
    private var statusRevision = 0
    var readIssue: AudioRelayIssue? { statusReadIssue ?? peerReadIssue }
    var isPreview: Bool { previewScenario != nil }
    var pairedPeers: [ApiClient.PeerSnapshot] { peers.filter { $0.trusted && $0.enabled } }
    var allowed: [String] { status?.allowed_interfaces ?? [] }
    var routes: [AudioRelayRoute] { AudioRelayRoute.choices(peers: peers, allowed: allowed).filter { $0.hostname == selectedPeer } }
    var route: AudioRelayRoute? { routes.first { $0.id == selectedRouteID } }
    var currentHealth: ApiClient.AudioLiveHealth? {
        guard status?.phase == "active",readIssue == nil,(status?.live_health_age_ms ?? .max)<3000 else {return nil}
        return status?.live_health
    }
    var canConfigure: Bool { !busy && readIssue == nil && (status?.idle == true || status?.pending == true) }
    var assessment: ApiClient.AudioNetworkAssessment? {
        guard let status else { return nil }
        if !status.idle {
            guard let interface = status.active_interface, let address = status.active_address else { return nil }
            return status.networks?.first { $0.hostname == status.peer && $0.interface == interface && $0.address == address && ($0.profile?.mode ?? .compatibility) == (status.requested_profile?.mode ?? .compatibility) }
        }
        guard let route else { return nil }
        return status.networks?.first { $0.hostname == route.hostname && $0.interface == route.interface && $0.address == route.address && ($0.profile?.mode ?? .compatibility) == selectedMode }
    }
    var issue: AudioRelayIssue? { readIssue ?? actionIssue ?? (status?.reason == dismissedReason ? nil : AudioRelayIssue.from(status?.reason)) }
    var outputMissing: Bool { !outputUID.isEmpty && !outputs.contains { $0.id == outputUID } }
    var canStart: Bool { status?.idle == true && status?.available == true && status?.profiles_supported == true && readIssue == nil && !busy && route != nil }

    init(request: @escaping Request = { try await ApiClient.shared.audio($0, arguments: $1) },
         peerLoader: @escaping () async -> ApiClient.PeersResult = { await ApiClient.shared.getPeers() },
         defaults: UserDefaults = .standard, preview: String? = nil) {
        self.request = request; self.peerLoader = peerLoader; self.defaults = defaults
        let stored = defaults.object(forKey: "audioRelay.receiveVolume") as? Double ?? 0.8
        volume = stored.isFinite ? min(1, max(0, stored)) : 0.8
        if let preview { setPreview(preview) }
    }

    func run() async {
        outputs = MacAudioDevices.outputs()
        if isPreview { return }
        await refresh(peers: true)
        var tick = 0
        while !Task.isCancelled {
            do { try await Task.sleep(for: .milliseconds(750)) } catch { return }
            tick += 1
            if tick % 4 == 0 { outputs = MacAudioDevices.outputs() }
            if !busy { await refresh(peers: tick % 4 == 0) }
        }
    }
    func refresh(peers includePeers: Bool = true) async {
        if isPreview { outputs = MacAudioDevices.outputs(); return }
        guard !refreshInFlight, !busy else { return }
        refreshInFlight = true
        let revision = statusRevision
        defer { refreshInFlight = false; loading = false }
        do {
            let next = try await request("audio_status", [:])
            guard revision == statusRevision, !Task.isCancelled else { return }
            apply(next); statusReadIssue = nil
            if includePeers {
                let result = await peerLoader()
                guard revision == statusRevision, !Task.isCancelled else { return }
                if result.4 { peers = result.1; peerReadIssue = nil; reconcileSelection() }
                else { peerReadIssue = AudioRelayIssue(kind: .service, raw: result.3 ?? "Device list is unavailable") }
            }
        } catch {
            if revision == statusRevision, !Task.isCancelled {
                statusReadIssue = AudioRelayIssue(kind: .service, raw: error.localizedDescription)
            }
        }
    }
    private func apply(_ next: ApiClient.AudioStatus) {
        if next.reason != status?.reason || next.session != status?.session { dismissedReason = nil }
        status = next
        outputUID = next.output_device_uid ?? ""
        if !next.idle, let peer = next.peer { selectedPeer = peer }
        if !editingVolume && volumeTask == nil && next.role == "receive" && next.phase == "active" { volume = Double(next.volume) }
        reconcileSelection()
    }
    func reconcileSelection() {
        if status?.idle != false, !pairedPeers.contains(where: { $0.hostname == selectedPeer }) {
            selectedPeer = pairedPeers.first?.hostname ?? ""
        }
        if let interface = status?.active_interface, let address = status?.active_address, status?.idle == false {
            selectedRouteID = routes.first { $0.interface == interface && $0.address == address }?.id ?? ""
        } else if !routes.contains(where: { $0.id == selectedRouteID }) {
            selectedRouteID = routes.first(where: { $0.online })?.id ?? routes.first?.id ?? ""
        }
    }
    func chooseInterface(_ interface: String) {
        guard canConfigure, status?.idle == true else { return }
        selectedRouteID = routes.first(where: { $0.interface == interface && $0.online })?.id
            ?? routes.first(where: { $0.interface == interface })?.id ?? ""
        actionIssue = nil
    }
    func chooseMode(_ mode: AudioRelayMode) {
        guard canConfigure, status?.idle == true, status?.profiles_supported == true else { return }
        selectedMode=mode; actionIssue=nil
    }
    func evaluate() async {
        guard status?.idle == true, status?.profiles_supported == true, let route else { return }
        await perform("audio_evaluate", ["hostname": route.hostname, "interface": route.interface, "address": route.address, "mode": selectedMode.rawValue])
    }
    func start() async {
        guard canStart, let route else { return }
        await perform("audio_start", ["hostname": route.hostname, "interface": route.interface, "address": route.address, "mode": selectedMode.rawValue])
    }
    func stop() async {
        guard let session = status?.session else { return }
        await perform("audio_stop", ["session": session])
    }
    func accept() async {
        guard status?.pending == true, !busy, let session = status?.session, !outputMissing else { return }
        guard status?.profiles_supported == true else {
            actionIssue=AudioRelayIssue.from("Update the complete app for atomic audio profile and initial volume configuration");return
        }
        await perform("audio_accept", ["session": session, "volume": volume])
    }
    func chooseOutput(_ uid: String) async {
        guard canConfigure else { return }
        await perform("audio_output", ["uid": uid.isEmpty ? NSNull() : uid as Any])
    }
    func recoverIssue() async {
        if issue?.kind == .network, status?.idle == true, route != nil {
            await evaluate()
        } else {
            outputs = MacAudioDevices.outputs()
            await refresh()
        }
    }
    func dismissIssue() {
        actionIssue = nil
        dismissedReason = status?.reason
    }
    func volumeChanged() {
        if !isPreview { defaults.set(volume, forKey: "audioRelay.receiveVolume") }
        volumeRevision += 1
        let revision = volumeRevision
        volumeTask?.cancel()
        volumeTask = Task { @MainActor [weak self] in
            do { try await Task.sleep(for: .milliseconds(180)) } catch { return }
            guard let self else { return }
            while self.busy {
                do { try await Task.sleep(for: .milliseconds(60)) } catch { return }
            }
            guard !Task.isCancelled, self.volumeRevision == revision,
                  self.status?.role == "receive", self.status?.phase == "active",
                  let session = self.status?.session else {
                if self.volumeRevision == revision { self.volumeTask = nil }; return
            }
            await self.perform("audio_volume", ["session": session, "volume": self.volume])
            if self.volumeRevision == revision { self.volumeTask = nil }
        }
    }
    func cancelViewTasks() { volumeTask?.cancel(); volumeTask = nil }
    func exportReport() async {
        guard !isPreview, !exportingReport else { return }
        exportingReport=true;reportMessage=nil
        defer { exportingReport=false }
        let zh=Loc.shared.lang == "zh-CN"
        do {
            let list:ApiClient.AudioReportList
            do {list=try await ApiClient.shared.audioReportList()}
            catch {exportClientReport();return}
            guard !list.reports.isEmpty else {reportMessage=zh ? "开始一次声音连接后即可导出报告。" : "Start an audio connection before exporting a report.";return}
            let selector=NSPopUpButton(frame:NSRect(x:0,y:0,width:460,height:28),pullsDown:false)
            for entry in list.reports {
                let date=Date(timeIntervalSince1970:Double(entry.started_ms)/1000).formatted(date:.abbreviated,time:.standard)
                selector.addItem(withTitle:"\(date) · \(entry.role) · \(entry.code)")
            }
            if let failed=list.reports.firstIndex(where:{!["normal_stop","incomplete_or_active"].contains($0.code)}) {selector.selectItem(at:failed)}
            let alert=NSAlert();alert.messageText=zh ? "选择诊断报告" : "Choose a diagnostic report"
            alert.informativeText=(zh ? "可选择重连前的故障。报告不包含声音、设备地址或密钥；保存后可附到 issue。" : "Select an earlier failure after reconnecting. Reports contain no audio, device addresses or keys. Attach the saved file to an issue.") + (list.storage_degraded ? (zh ? "\n部分记录未能保存到磁盘。" : "\nSome records could not be saved to disk.") : "")
            alert.accessoryView=selector;alert.addButton(withTitle:zh ? "继续" : "Continue");alert.addButton(withTitle:zh ? "取消" : "Cancel")
            guard alert.runModal() == .alertFirstButtonReturn else {return}
            let report=try await ApiClient.shared.audioReportExport(list.reports[selector.indexOfSelectedItem].report_id)
            let panel=NSSavePanel();panel.nameFieldStringValue=report.filename;panel.allowedContentTypes=[UTType(filenameExtension:"md") ?? .plainText]
            guard panel.runModal() == .OK,let url=panel.url else {return}
            try report.markdown.write(to:url,atomically:true,encoding:.utf8)
            reportMessage=zh ? "诊断报告已保存，可作为 issue 附件。" : "Diagnostic report saved. Attach it to your issue."
        } catch { reportMessage=zh ? "诊断报告导出失败：\(error.localizedDescription)" : "Report export failed: \(error.localizedDescription)" }
    }
    private func exportClientReport() {
        let panel=NSSavePanel();panel.nameFieldStringValue="TailSync-audio-client-\(Int(Date().timeIntervalSince1970)).md"
        panel.allowedContentTypes=[UTType(filenameExtension:"md") ?? .plainText]
        guard panel.runModal() == .OK,let url=panel.url else{return}
        let version=Bundle.main.object(forInfoDictionaryKey:"CFBundleShortVersionString") as? String ?? "development"
        let text="""
        # TailSync audio client report

        Scope: frontend only; audio backend diagnostics unavailable. This file does not establish the audio disconnection cause.
        Time: \(Date().ISO8601Format())
        App: \(version)
        OS: \(ProcessInfo.processInfo.operatingSystemVersionString)
        Error: diagnostic_backend_unavailable

        ## Issue description / 问题描述

        - What happened / 发生了什么：
        - Approximate time, timezone and audio direction / 时间、时区与方向：
        - Reproduction steps / 复现步骤：

        No audio, keys, hostnames, device addresses, raw errors or clipboard content are included.
        """
        do {try text.write(to:url,atomically:true,encoding:.utf8);reportMessage=Loc.shared.lang == "zh-CN" ? "后台报告不可用，已保存界面诊断摘要；可附到 issue。" : "Backend report unavailable; frontend summary saved for your issue."}
        catch {reportMessage=error.localizedDescription}
    }
    private func perform(_ command: String, _ arguments: [String: Any]) async {
        guard !busy else { return }
        statusRevision += 1
        busy = true; actionIssue = nil
        let previousReason = status?.reason
        defer { busy = false }
        if isPreview {
            switch command {
            case "audio_stop": setPreview("ready")
            case "audio_start": setPreview("sending")
            case "audio_accept": setPreview("receiving")
            case "audio_evaluate": setPreview("ready")
            case "audio_output": outputUID = arguments["uid"] as? String ?? ""
            default: break
            }
            return
        }
        do {
            apply(try await request(command, arguments)); statusReadIssue = nil
            if status?.reason == previousReason { dismissedReason = previousReason }
        }
        catch { actionIssue = AudioRelayIssue.from(error.localizedDescription) ?? AudioRelayIssue(kind: .other, raw: error.localizedDescription) }
    }

    /// Explicit UI-only fixtures; no API, pairing, playback or capture is performed.
    func setPreview(_ scenario: String) {
        let previewInterface = route?.interface ?? "lan"
        let previewAddress = route?.address ?? "192.168.1.28"
        previewScenario = scenario; loading = false; statusReadIssue = nil; peerReadIssue = nil; actionIssue = nil; dismissedReason = nil
        let routes: [[String: Any]] = ["lan", "tailscale", "iroh"].map {
            ["interface": $0, "address": $0 == "iroh" ? "preview-endpoint" : ($0 == "lan" ? "192.168.1.28" : "100.80.20.4"), "online": true, "connected": $0 == "lan", "status": "online"]
        }
        let peer: [String: Any] = ["hostname": "Studio PC", "trusted": true, "enabled": true, "online": true, "routes": routes]
        peers = scenario == "empty" ? [] : [(try! JSONDecoder().decode(ApiClient.PeerSnapshot.self, from: JSONSerialization.data(withJSONObject: peer)))]
        selectedPeer = peers.first?.hostname ?? ""
        let active = ["receiving", "sending", "incoming"].contains(scenario)
        let previewTransport = previewInterface == "iroh" ? "iroh_direct" : previewInterface
        let values: (Int,Int,Int,Int) = selectedMode == .latency ? (20,8,20,1440) : selectedMode == .continuity ? (80,16,40,2048) : (30,8,20,3840)
        let profile: [String:Any] = ["version":1,"mode":selectedMode.rawValue,"network_wait_ms":values.0,"jitter_capacity_frames":values.1,"pcm_target_ms":values.2,"max_callback_frames":values.3]
        var network: [String: Any] = ["hostname": "Studio PC", "interface": previewInterface, "address": previewAddress, "phase": scenario == "error" ? "rejected" : "ready", "issues": scenario == "error" ? ["jitter", "loss"] : [], "transport": previewTransport, "valid_for_seconds": 24, "report": ["loss_percent": scenario == "error" ? 3.2 : 0, "longest_loss_ms": 0, "rtt_p95_ms": 12, "jitter_p95_ms": scenario == "error" ? 28 : 4]]
        network["profile"]=profile
        var object: [String: Any] = ["available": true, "profiles_supported": true, "diagnostics_supported":true, "live_health_age_ms":300, "live_health":["rtt_ms":12,"transport":previewTransport,"last_media_age_ms":3,"native_underruns":0], "phase": active ? (scenario == "incoming" ? "awaiting_acceptance" : "active") : "idle", "volume": volume, "allowed_interfaces": ["lan", "tailscale", "iroh"], "output_selection_supported": true, "networks": ["idle", "empty", "incoming"].contains(scenario) ? [] : [network]]
        if scenario == "iroh-only" { object["allowed_interfaces"] = ["iroh"]; object["networks"] = [] as [[String: Any]] }
        if active {
            object["requested_profile"]=profile
            object["profile_compatibility"]="profile_v1"
            if scenario != "incoming" { object["active_profile"]=profile }
            object["peer"] = "Studio PC"; object["role"] = scenario == "sending" ? "send" : "receive"; object["session"] = [UInt8](repeating: 1, count: 16)
            object["active_interface"] = previewInterface; object["active_address"] = previewAddress; object["active_transport"] = previewTransport
            object["stats"] = ["received": 18420, "lost": 0, "underruns": 0, "scheduler_skipped": 0]
        }
        status = try! JSONDecoder().decode(ApiClient.AudioStatus.self, from: JSONSerialization.data(withJSONObject: object))
        if scenario == "output-error" { actionIssue = AudioRelayIssue(kind: .output, raw: "selected audio output device is unavailable") }
        if scenario == "service-error" { statusReadIssue = AudioRelayIssue(kind: .service, raw: "Local audio service is unavailable") }
        reconcileSelection()
    }
}

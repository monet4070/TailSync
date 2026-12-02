import SwiftUI

@MainActor
struct AudioRelayView: View {
    @StateObject private var model: AudioRelayController
    @ObservedObject private var loc = Loc.shared
    @Environment(\.tailSyncSelection) private var inheritedTheme
    @Environment(\.colorScheme) private var scheme
    private let themeOverride: String?
    @State private var previousVolume = 0.8
    @State private var showingPeers = false
    @State private var showingOutputs = false

    init(controller: AudioRelayController? = nil, themeOverride: String? = nil) {
        _model = StateObject(wrappedValue: controller ?? AudioRelayController())
        self.themeOverride = themeOverride
    }
    private var zh: Bool { loc.lang == "zh-CN" }
    private func t(_ chinese: String, _ english: String) -> String { zh ? chinese : english }
    private var theme: TailSyncThemeSelection { themeOverride.map { TailSyncThemeSelection(builtin: TailSyncColorTheme(storedValue: $0)) } ?? inheritedTheme }
    private var palette: TailSyncThemePalette { theme.palette(for: scheme) }
    private var active: Bool { model.status?.phase == "active" }
    private var idle: Bool { model.status?.idle ?? true }
    private var canSend: Bool { if #available(macOS 14.2, *) { return true }; return false }
    private var interface: String? { idle ? model.route?.interface : model.status?.active_interface }
    private var radius: CGFloat { theme.component("panel", scheme: scheme)?.radius ?? theme.metrics.cardRadius }
    private var borderWidth: CGFloat { theme.builtin == .highContrast ? 2 : 1 }
    private var divider: some View { Rectangle().fill(palette.dividerColor).frame(height: borderWidth) }
    private func routeName(_ value: String) -> String { switch value { case "lan": return t("局域网", "LAN"); case "tailscale": return "Tailscale"; case "iroh": return "Iroh"; default: return value } }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 18) {
                header
                if let issue = model.issue { issueNotice(issue) }
                controls
                HStack(alignment:.top,spacing:12) {
                    connectionDetails.frame(maxWidth:.infinity,alignment:.leading)
                    Button {Task {await model.exportReport()}} label:{Label(t("诊断报告…", "Report…"),systemImage:"square.and.arrow.up")}
                        .buttonStyle(actionStyle()).disabled(model.isPreview || model.exportingReport)
                        .help(t("导出本次或重连前的诊断报告，可作为 issue 附件", "Export this session or an earlier failure for an issue"))
                }
                diagnosticsRow
                if model.isPreview { previewControls }
            }
            .padding(24)
            .frame(maxWidth: 700, alignment: .leading)
            .frame(maxWidth: .infinity)
        }
        .font(theme.readingFont(size: 13))
        .foregroundStyle(palette.primaryColor)
        .background(palette.windowColor)
        .tint(palette.accentColor)
        .task { await model.run() }
        .onDisappear { model.cancelViewTasks() }
        .onChange(of: model.selectedPeer) { _ in model.reconcileSelection() }
        .onChange(of: model.volume) { _ in model.volumeChanged() }
    }

    private var header: some View {
        HStack(spacing: 12) {
            Text(t("声音接力", "Audio Relay")).font(theme.displayFont(size: 22, weight: .medium))
            Spacer(minLength: 8)
            HStack(spacing: 6) {
                Circle().fill(model.readIssue != nil ? palette.warningColor : active ? palette.positiveColor : palette.tertiaryColor).frame(width: 5, height: 5)
                Text(model.readIssue != nil ? t("状态待确认", "Status unavailable") : phaseTitle)
                    .font(theme.readingFont(size: 11)).foregroundStyle(palette.secondaryColor)
            }
            Button { Task { await model.refresh() } } label: {
                Image(systemName: "arrow.clockwise").frame(width: 24, height: 24).contentShape(Rectangle())
            }
            .buttonStyle(actionStyle()).foregroundStyle(palette.secondaryColor)
            .help(t("刷新设备与声音状态", "Refresh devices and audio status"))
            .accessibilityLabel(t("刷新声音状态", "Refresh audio status"))
        }.padding(.horizontal, 2)
    }
    private var phaseTitle: String {
        switch model.status?.phase {
        case "active": return model.status?.role == "receive" ? t("正在接收", "Receiving") : t("正在发送", "Sending")
        case "awaiting_acceptance": return t("收到请求", "Incoming request")
        case "awaiting_remote_acceptance": return t("等待对方确认", "Awaiting acceptance")
        case "evaluating_network": return t("检测中", "Checking route")
        case "connecting": return t("连接中", "Connecting")
        case "stopping": return t("停止中", "Stopping")
        default: return model.loading ? t("加载中", "Loading") : t("未开始", "Not started")
        }
    }

    private var controls: some View {
        VStack(spacing: 0) {
            deviceRow
            if !model.pairedPeers.isEmpty || !idle {
                routeRow
                modeRow
                networkRow
            }
            divider
            playbackRows
            divider
            actionRow
        }
        .background(theme.component("panel", scheme: scheme)?.backgroundColor ?? palette.surfaceColor, in: RoundedRectangle(cornerRadius: radius))
        .overlay(RoundedRectangle(cornerRadius: radius).stroke(theme.component("panel", scheme: scheme)?.borderColor ?? palette.borderColor, lineWidth: borderWidth))
    }
    private func rowLabel(_ title: String) -> some View {
        Text(title).font(theme.readingFont(size: 12)).foregroundStyle(palette.secondaryColor)
            .frame(width: 64, alignment: .leading)
    }
    private func menuLabel(_ title: String) -> some View {
        HStack(spacing: 8) {
            Text(title).lineLimit(1).truncationMode(.middle)
            Spacer(minLength: 0)
            Image(systemName: "chevron.down").font(.system(size: 9, weight: .semibold)).foregroundStyle(palette.tertiaryColor)
        }
        .font(theme.readingFont(size: 13))
        .padding(.horizontal, 10).frame(height: 30)
        .background(palette.softSurfaceColor, in: RoundedRectangle(cornerRadius: theme.metrics.controlRadius))
        .overlay(RoundedRectangle(cornerRadius:theme.metrics.controlRadius).stroke(palette.secondaryColor.opacity(0.45),lineWidth:1))
        .contentShape(RoundedRectangle(cornerRadius: theme.metrics.controlRadius))
    }
    private func modeName(_ mode: AudioRelayMode) -> String {
        switch mode { case .compatibility: return t("兼容基线", "Compatibility baseline"); case .latency: return t("延迟优先（实验）", "Latency · experimental"); case .continuity: return t("连续性优先（实验）", "Continuity · experimental") }
    }
    private var modeRow: some View {
        let shown=idle ? model.selectedMode : model.status?.requested_profile?.mode ?? .compatibility
        return VStack(alignment:.leading,spacing:5) {
            HStack(spacing:12) {
                rowLabel(t("播放模式", "Mode"))
                Picker(t("播放模式", "Playback mode"),selection:Binding(get:{shown},set:{model.chooseMode($0)})) {
                    ForEach(AudioRelayMode.allCases,id:\.self) { mode in Text(modeName(mode)).tag(mode) }
                }.labelsHidden().frame(maxWidth: .infinity).disabled(!idle || !model.canConfigure || model.status?.profiles_supported != true)
            }
            Text(modeHint(shown)).font(theme.readingFont(size:10)).foregroundStyle(palette.secondaryColor).padding(.leading,76)
        }.frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal,16).padding(.bottom,10)
    }
    private func modeHint(_ shown: AudioRelayMode) -> String {
        guard model.status?.profiles_supported == true else { return t("更新完整安装包后可使用模式与首帧音量保护", "Update the complete app for playback modes and initial volume protection") }
        if !idle {
            let current=model.status?.active_profile.map {t("已生效：", "Active: ")+modeName($0.mode)} ?? t("请求：", "Requested: ")+modeName(shown)
            return current + (model.status?.profile_compatibility == "legacy_baseline" ? t(" · 旧端兼容", " · legacy compatibility") : "") + t("；停止后可切换", "; stop to change")
        }
        switch shown { case .compatibility: return t("旧端使用明确的兼容参数", "Explicit baseline for older peers"); case .latency: return t("较短播放等待；实验模式，实际效果待设备验证", "Shorter waiting; experimental and pending device validation"); case .continuity: return t("为短暂波动留更多余量，声音会稍晚；实验模式", "More room for short bursts, with later playback; experimental") }
    }
    private var deviceRow: some View {
        HStack(spacing: 12) {
            rowLabel(t("对端设备", "Device"))
            if model.pairedPeers.isEmpty && idle {
                Text(t("尚未添加设备", "No paired devices")).foregroundStyle(palette.secondaryColor)
                Spacer(minLength: 0)
                Button(t("添加", "Add")) { openConnections() }.buttonStyle(actionStyle())
            } else {
                Button { showingPeers = true } label: { menuLabel(idle ? model.selectedPeer : model.status?.peer ?? model.selectedPeer) }
                .buttonStyle(.plain)
                .popover(isPresented: $showingPeers, arrowEdge: .bottom) {
                    VStack(spacing: 2) {
                        ForEach(model.pairedPeers) { peer in
                            selectionOption(peer.hostname, selected: model.selectedPeer == peer.hostname) {
                                model.selectedPeer = peer.hostname; showingPeers = false
                            }
                        }
                    }.padding(6).frame(minWidth: 240)
                }
                .disabled(!model.canConfigure || !idle).accessibilityLabel(t("对端设备", "Remote device"))
                Text(active || model.pairedPeers.first(where: { $0.hostname == model.selectedPeer })?.online == true ? t("在线", "Online") : t("离线", "Offline"))
                    .font(theme.readingFont(size: 11)).foregroundStyle(palette.secondaryColor)
            }
        }.padding(.horizontal, 16).padding(.top, 16).padding(.bottom, 10)
    }
    private var routeRow: some View {
        HStack(spacing: 12) {
            rowLabel(t("传输链路", "Route"))
            HStack(spacing: 3) {
                ForEach(["lan", "tailscale", "iroh"], id: \.self) { type in
                    let available = model.routes.contains { $0.interface == type }
                    let selected = interface == type
                    Button { model.chooseInterface(type) } label: {
                        Text(routeName(type)).font(theme.readingFont(size: 12, weight: selected ? .medium : .regular))
                            .foregroundStyle(selected ? palette.accentColor : available ? palette.secondaryColor : palette.tertiaryColor)
                            .frame(maxWidth: .infinity).frame(height: 28)
                            .background(selected ? palette.accentSoftColor : Color.clear, in: RoundedRectangle(cornerRadius: max(0, theme.metrics.controlRadius - 2)))
                            .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain).disabled(!available || !model.canConfigure || !idle)
                    .accessibilityLabel(routeName(type))
                    .accessibilityValue(selected ? t("已选择", "Selected") : available ? t("可用", "Available") : unavailableRoute(type))
                    .accessibilityAddTraits(selected ? .isSelected : [])
                    .help(available ? routeName(type) : unavailableRoute(type))
                }
            }.padding(3).background(palette.softSurfaceColor, in: RoundedRectangle(cornerRadius: theme.metrics.controlRadius))
        }.padding(.horizontal, 16).padding(.bottom, 12)
    }
    private func unavailableRoute(_ type: String) -> String {
        model.allowed.contains(type) ? t("未发现此链路", "Route not discovered") : t("当前连接策略未启用", "Disabled by connection policy")
    }
    private var networkRow: some View {
        HStack(alignment: .top, spacing: 12) {
            rowLabel(t("网络状况", "Network")).padding(.top, 5)
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 8) {
                    Text(networkTitle).font(theme.readingFont(size: 12)).foregroundStyle(networkColor)
                    if let path = transportName { Text(path).font(theme.readingFont(size: 11)).foregroundStyle(palette.tertiaryColor) }
                    Spacer(minLength: 4)
                    if model.busy || model.status?.phase == "evaluating_network" { ProgressView().controlSize(.mini) }
                    if idle {
                        Button(t("检测", "Check")) { Task { await model.evaluate() } }
                            .buttonStyle(actionStyle()).disabled(model.busy || model.route == nil || model.readIssue != nil || model.status?.available != true || model.status?.profiles_supported != true)
                            .accessibilityLabel(t("检测网络", "Check route"))
                    }
                }
                if active {
                    if let health=model.currentHealth {
                        VStack(alignment:.leading,spacing:4) {
                            HStack(spacing:14) {
                                metric(t("往返", "RTT"), value:health.rtt_ms, unit:"ms", warning:80)
                                Text(t("更新于 ", "Updated ")+String(format:"%.1f",Double(model.status?.live_health_age_ms ?? 0)/1000)+t(" 秒前", "s ago"))
                            }
                            Text((model.status?.role == "receive" ? t("最近收包 ", "Last receive ") : t("最近提交 ", "Last submit "))+"\(health.last_media_age_ms)ms"+t(" 前 · 欠载累计 ", " ago · total underruns ")+"\(health.native_underruns)")
                        }.font(theme.readingFont(size:11)).foregroundStyle(palette.secondaryColor)
                    } else {
                        Text(t("实时数据待更新", "Live data unavailable or stale")).font(theme.readingFont(size:11)).foregroundStyle(palette.warningColor)
                    }
                } else if let report = model.assessment?.report {
                    Text(preflightTime).font(theme.readingFont(size:10)).foregroundStyle(palette.secondaryColor)
                    HStack(spacing: 14) {
                        metric(t("往返", "RTT"), value: report.rtt_p95_ms, unit: "ms", warning: 80)
                        metric(t("抖动", "Jitter"), value: report.jitter_p95_ms, unit: "ms", warning: 15)
                        metric(t("丢包", "Loss"), value: report.loss_percent, unit: "%", warning: 1)
                    }.accessibilityElement(children: .combine).accessibilityHint(t("启动前网络检测", "Pre-start network check"))
                }
                if model.assessment?.phase == "rejected" && !active {
                    Text(networkDetail).font(theme.readingFont(size: 11)).foregroundStyle(palette.warningColor)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }.padding(.horizontal, 16).padding(.bottom, 16)
    }
    private func metric(_ label: String, value: Double?, unit: String, warning: Double) -> some View {
        HStack(spacing: 4) {
            Text(label).foregroundStyle(palette.tertiaryColor)
            Text(value.map { String(format: unit == "%" ? "%.1f" : "%.0f", $0) + unit } ?? "—")
                .monospacedDigit().foregroundStyle((value ?? 0) > warning ? palette.warningColor : palette.secondaryColor)
        }.font(theme.readingFont(size: 11)).fixedSize()
    }

    private var outputTitle: String {
        if model.outputMissing { return t("所选设备已断开", "Selected device disconnected") }
        if !model.outputUID.isEmpty { return model.outputs.first { $0.id == model.outputUID }?.name ?? "" }
        return t("系统默认", "System default") + (model.outputs.first { $0.isDefault }.map { " · " + $0.name } ?? "")
    }
    private var preflightTime:String {
        guard let ms=model.assessment?.measured_at_ms else {return t("上次启动前检测 · 非实时", "Previous preflight · not live")}
        return t("启动前检测：", "Preflight: ")+Date(timeIntervalSince1970:Double(ms)/1000).formatted(date:.omitted,time:.standard)+t(" · 非实时", " · not live")
    }
    private var diagnosticsRow:some View {
        VStack(alignment:.leading,spacing:7) {
            if model.status?.diagnostics_storage_degraded == true {Text(t("部分诊断记录未保存到磁盘，请尽快导出。", "Some evidence could not be saved to disk; export it now.")).font(theme.readingFont(size:10)).foregroundStyle(palette.warningColor)}
            if let message=model.reportMessage {Text(message).font(theme.readingFont(size:11)).foregroundStyle(palette.secondaryColor).textSelection(.enabled)}
        }
    }
    private var playbackRows: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 12) {
                rowLabel(t("本机输出", "Output"))
                Button { showingOutputs = true } label: { menuLabel(outputTitle) }
                .buttonStyle(.plain)
                .popover(isPresented: $showingOutputs, arrowEdge: .bottom) {
                    VStack(spacing: 2) {
                        selectionOption(t("系统默认", "System default"), selected: model.outputUID.isEmpty) {
                            showingOutputs = false; Task { await model.chooseOutput("") }
                        }
                        divider.padding(.vertical, 3)
                        ForEach(model.outputs) { output in
                            selectionOption(output.name, selected: model.outputUID == output.id) {
                                showingOutputs = false; Task { await model.chooseOutput(output.id) }
                            }
                        }
                    }.padding(6).frame(minWidth: 240)
                }
                .disabled(!model.canConfigure || model.status?.output_selection_supported != true)
                .accessibilityLabel(t("输出设备", "Output device"))
                .help(outputTitle + t("；系统默认跟随系统，指定设备保持固定", "; system default follows changes, explicit devices remain fixed"))
            }
            HStack(spacing: 12) {
                rowLabel(t("接收音量", "Volume"))
                Button {
                    if model.volume > 0 { previousVolume = model.volume; model.volume = 0 }
                    else { model.volume = previousVolume }
                } label: {
                    Image(systemName: model.volume == 0 ? "speaker.slash" : "speaker.wave.2").frame(width: 22, height: 26).contentShape(Rectangle())
                }.buttonStyle(.plain).foregroundStyle(palette.secondaryColor).accessibilityLabel(t("切换静音", "Toggle mute"))
                Slider(value: $model.volume, in: 0...1, onEditingChanged: { model.editingVolume = $0 })
                    .controlSize(.small).accessibilityLabel(t("接收音量", "Receive volume"))
                    .accessibilityValue("\(Int(model.volume * 100))%")
                Text("\(Int((model.volume * 100).rounded()))%")
                    .font(theme.readingFont(size: 12)).monospacedDigit().foregroundStyle(palette.secondaryColor).frame(width: 35, alignment: .trailing)
            }.disabled(model.status?.role == "send" && !idle)
                .help(t("仅调节本机接收的声音", "Adjusts only audio received on this Mac"))
            if model.outputMissing || model.status?.output_selection_supported == false || active {
                Text(model.outputMissing ? t("请选择可用输出设备", "Choose an available output") : model.status?.output_selection_supported == false ? t("更新完整安装包后可选择输出设备", "Update the complete app to select an output") : t("停止接力后可更改输出设备", "Stop the relay to change output"))
                    .font(theme.readingFont(size: 11)).foregroundStyle(model.outputMissing ? palette.warningColor : palette.tertiaryColor)
                    .padding(.leading, 76)
            }
        }.padding(16)
    }
    private func selectionOption(_ title: String, selected: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 8) {
                Text(title).lineLimit(2)
                Spacer(minLength: 12)
                Image(systemName: "checkmark").font(.system(size: 10, weight: .semibold)).opacity(selected ? 1 : 0)
            }.font(theme.readingFont(size: 12)).foregroundStyle(palette.primaryColor)
                .padding(.horizontal, 9).padding(.vertical, 8)
                .background(selected ? palette.softSurfaceColor : Color.clear, in: RoundedRectangle(cornerRadius: theme.metrics.controlRadius))
                .contentShape(Rectangle())
        }.buttonStyle(.plain).accessibilityAddTraits(selected ? .isSelected : [])
    }

    private var actionHint: String {
        if model.status?.pending == true { return t("允许后在本机播放", "Accept to play on this Mac") }
        if active { return t("关闭窗口后继续接力", "Audio continues when this window closes") }
        if !idle { return model.status?.phase == "awaiting_remote_acceptance" ? t("请对方允许接收", "Ask the other device to accept") : t("正在准备声音连接", "Preparing the audio connection") }
        if model.status?.available == false { return t("声音组件不可用", "Audio components unavailable") }
        if !canSend { return t("发送需 macOS 14.2+", "Sending requires macOS 14.2+") }
        if model.pairedPeers.isEmpty { return t("添加设备后开始", "Pair a device to begin") }
        return t("对方确认后自动检测并播放", "Accept, then check and play automatically")
    }
    private var actionRow: some View {
        HStack(spacing: 12) {
            Text(actionHint).font(theme.readingFont(size: 11)).foregroundStyle(palette.tertiaryColor)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 4)
            if model.status?.pending == true {
                Button(t("拒绝", "Decline")) { Task { await model.stop() } }.buttonStyle(actionStyle()).disabled(model.busy)
                Button(t("允许接收", "Accept")) { Task { await model.accept() } }
                    .buttonStyle(actionStyle(primary: true)).disabled(model.busy || model.outputMissing || model.readIssue != nil)
            } else if !idle {
                Button(model.status?.phase == "evaluating_network" ? t("取消检测", "Cancel check") : t("停止接力", "Stop relay")) { Task { await model.stop() } }
                    .buttonStyle(actionStyle()).disabled(model.busy || model.status?.session == nil)
            } else {
                Button(t("发送声音", "Send audio")) { Task { await model.start() } }
                    .buttonStyle(actionStyle(primary: true)).disabled(!model.canStart || !canSend)
            }
        }.padding(16)
    }

    private var connectionDetails: some View {
        DisclosureGroup {
            VStack(alignment: .leading, spacing: 9) {
                Text(networkDetail).fixedSize(horizontal: false, vertical: true)
                Text(t("检测按钮仅用于提前查看网络。往返延迟不代表声音总延迟。", "Check is optional. Network RTT is not end-to-end audio latency."))
                    .fixedSize(horizontal: false, vertical: true)
                Text(t("本机输出仅用于接收。选择「系统默认」会跟随系统切换；指定设备不会自动改到其他设备。", "Output is used for receiving. System default follows system changes; explicit devices never fall back."))
                if let route = model.route {
                    let addresses = model.routes.filter { $0.interface == route.interface }
                    if addresses.count > 1 {
                        Picker(t("链路地址", "Route address"), selection: $model.selectedRouteID) {
                            ForEach(addresses) { Text($0.address).tag($0.id) }
                        }.disabled(!model.canConfigure || !idle)
                    } else {
                        Text(routeName(route.interface) + " · " + route.address)
                            .lineLimit(2).truncationMode(.middle).textSelection(.enabled)
                    }
                }
                if model.allowed.count < 3 {
                    HStack {
                        Text(t("部分链路受连接策略限制", "Some routes are disabled by connection policy"))
                        Spacer(minLength: 4)
                        Button(t("调整", "Change")) { openConnections() }.buttonStyle(.plain).foregroundStyle(palette.accentColor)
                    }
                }
                if active, model.status?.role == "receive", let stats = model.status?.stats {
                    Text(t("播放记录：补偿 ", "Playback: concealed ") + "\(stats.lost)" + t(" 帧，欠载 ", " frames, underruns ") + "\(stats.underruns)")
                }
            }.font(theme.readingFont(size: 11)).foregroundStyle(palette.secondaryColor).padding(.top, 10).padding(.leading, 4)
        } label: {
            Text(t("连接详情", "Connection details")).font(theme.readingFont(size: 11)).foregroundStyle(palette.secondaryColor)
        }.padding(10).background(palette.softSurfaceColor,in:RoundedRectangle(cornerRadius:theme.metrics.controlRadius))
            .overlay(RoundedRectangle(cornerRadius:theme.metrics.controlRadius).stroke(palette.secondaryColor.opacity(0.35),lineWidth:1))
    }
    private var networkTitle: String {
        if model.readIssue != nil { return t("状态待确认", "Status unavailable") }
        if model.status?.phase == "evaluating_network" { return t("检测中…", "Checking…") }
        if active { return t("传输中", "Streaming") }
        guard let assessment = model.assessment else { return model.status?.pending == true ? t("接收后自动检测", "Checked after acceptance") : t("连接时自动检测", "Checked when connecting") }
        switch assessment.phase {
        case "ready": return t("适合传输", "Ready for audio")
        case "expired": return t("连接时自动重测", "Checked again when connecting")
        default: return t("未达标", "Poor connection")
        }
    }
    private var networkColor: Color {
        model.readIssue != nil ? palette.secondaryColor : active || model.assessment?.phase == "ready" ? palette.positiveColor : model.assessment?.phase == "rejected" ? palette.warningColor : palette.secondaryColor
    }
    private var transportName: String? {
        switch active ? model.currentHealth?.transport : model.assessment?.transport {
        case "iroh_direct": return t("直连", "Direct")
        case "iroh_relay": return t("中继", "Relayed")
        default: return nil
        }
    }
    private var networkDetail: String {
        if active { return t("实时往返来自当前媒体连接；补偿与欠载为会话累计。往返不等于声音延迟。", "Live RTT is from this media connection; concealment/underruns are session totals. RTT is not audio latency.") }
        guard let assessment = model.assessment else { return model.status?.pending == true ? t("允许接收后检测链路，达标才会播放。", "After acceptance, the route is checked before playback starts.") : t("发送后由对方确认，两端会自动检测网络；检测通过才会采集和播放。", "After acceptance, both devices check the network automatically before capture and playback.") }
        if assessment.phase == "ready" { return String(format: t("上次检测结果还有效 %d 秒；开始接力时会自动重测。", "Previous check valid for %d more seconds; each relay checks again automatically."), assessment.valid_for_seconds) }
        if assessment.phase == "expired" { return t("上次检测已到期；发送声音时会自动重新检测。", "The previous check expired; sending audio checks the route automatically.") }
        let names = assessment.issues.map { issue in
            switch issue {
            case "loss": return t("丢包偏高", "High loss")
            case "burst_loss": return t("连续丢包", "Burst loss")
            case "latency": return t("往返延迟偏高", "High RTT")
            case "jitter": return t("抖动偏高", "High jitter")
            case "late_packets": return t("迟到数据偏多", "Late packets")
            case "route_changed": return t("链路发生变化", "Route changed")
            case "no_media_path": return t("声音链路不可达", "Media path unavailable")
            case "incomplete": return t("检测未完成", "Check incomplete")
            default: return t("检测未通过", "Check failed")
            }
        }
        return (names.isEmpty ? "" : names.joined(separator: t("、", ", ")) + t("。", ". ")) + t("请换一条链路重试。", "Try another route.")
    }
    private func issueNotice(_ issue: AudioRelayIssue) -> some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "exclamationmark.circle").foregroundStyle(palette.warningColor).padding(.top, 1)
            VStack(alignment: .leading, spacing: 5) {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(issue.title(chinese: zh)).font(theme.readingFont(size: 12, weight: .medium))
                    Spacer(minLength: 4)
                    Button(issue.kind == .network && idle ? t("重测", "Check again") : t("刷新", "Refresh")) { Task { await model.recoverIssue() } }
                        .buttonStyle(.plain).foregroundStyle(palette.accentColor).disabled(model.busy)
                    if model.readIssue == nil {
                        Button { model.dismissIssue() } label: { Image(systemName: "xmark").font(.system(size: 9)).frame(width: 18, height: 18).contentShape(Rectangle()) }
                            .buttonStyle(.plain).foregroundStyle(palette.secondaryColor).accessibilityLabel(t("关闭提示", "Dismiss"))
                    }
                }
                Text(issue.recovery(chinese: zh)).font(theme.readingFont(size: 11)).foregroundStyle(palette.secondaryColor).fixedSize(horizontal: false, vertical: true)
                DisclosureGroup(t("错误详情", "Error details")) {
                    Text(issue.raw).font(.system(size: 10, design: .monospaced)).textSelection(.enabled).frame(maxWidth: .infinity, alignment: .leading)
                }.font(theme.readingFont(size: 10)).foregroundStyle(palette.secondaryColor)
            }
        }.padding(12).background(palette.warningSoftColor.opacity(0.08), in: RoundedRectangle(cornerRadius: radius))
    }
    private var previewControls: some View {
        HStack(spacing: 8) {
            Text(t("示例预览 · 不连接设备或录音", "UI preview · no connection or capture"))
            Spacer(minLength: 4)
            Menu {
                ForEach(["idle", "ready", "iroh-only", "sending", "receiving", "incoming", "error", "output-error", "service-error", "empty"], id: \.self) { state in
                    Button(previewName(state)) { model.setPreview(state) }
                }
            } label: {
                HStack(spacing: 5) { Text(previewName(model.previewScenario ?? "idle")); Image(systemName: "chevron.down").font(.system(size: 8)) }
            }.menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize().accessibilityLabel(t("预览状态", "Preview state"))
        }.font(theme.readingFont(size: 10)).foregroundStyle(palette.tertiaryColor).padding(.horizontal, 2)
    }
    private func previewName(_ state: String) -> String {
        switch state {
        case "ready": return t("检测通过", "Ready")
        case "iroh-only": return t("仅 Iroh", "Iroh only")
        case "sending": return t("正在发送", "Sending")
        case "receiving": return t("正在接收", "Receiving")
        case "incoming": return t("接收请求", "Incoming")
        case "error": return t("网络不佳", "Poor network")
        case "output-error": return t("输出错误", "Output error")
        case "service-error": return t("服务错误", "Service error")
        case "empty": return t("没有设备", "No devices")
        default: return t("待连接", "Idle")
        }
    }
    private func openConnections() { if !model.isPreview { AppDelegate.showConnections() } }
    private func actionStyle(primary: Bool = false) -> AudioRelayButtonStyle {
        AudioRelayButtonStyle(theme: theme, scheme: scheme, primary: primary)
    }
}

private struct AudioRelayButtonStyle: ButtonStyle {
    let theme: TailSyncThemeSelection
    let scheme: ColorScheme
    let primary: Bool
    @Environment(\.isEnabled) private var enabled
    @State private var hovering = false
    func makeBody(configuration: Configuration) -> some View {
        let palette = theme.palette(for: scheme)
        let tokens = theme.component("button", state: configuration.isPressed ? "pressed" : "default", scheme: scheme)
        return configuration.label.font(theme.readingFont(size: 12, weight: .medium))
            .padding(.horizontal, 12).frame(height: 30)
            .foregroundStyle(primary ? palette.accentContrastColor : tokens?.foregroundColor ?? palette.primaryColor)
            .background(primary ? palette.accentColor : tokens?.backgroundColor ?? palette.softSurfaceColor, in: RoundedRectangle(cornerRadius: tokens?.radius ?? theme.metrics.controlRadius))
            .overlay(RoundedRectangle(cornerRadius:tokens?.radius ?? theme.metrics.controlRadius).stroke(primary ? palette.accentColor : palette.secondaryColor.opacity(hovering && enabled ? 0.85 : 0.5),lineWidth:1))
            .brightness(hovering && enabled ? -0.035 : 0)
            .onHover {hovering=$0}
            .opacity(enabled ? (configuration.isPressed ? 0.8 : 1) : 0.42)
    }
}

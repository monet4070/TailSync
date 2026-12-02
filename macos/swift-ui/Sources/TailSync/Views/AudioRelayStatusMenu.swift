import AppKit

/// A compact companion to the full Audio Relay window. Uses the same receive
/// volume controller, so the menu never changes the Mac's system volume.
@MainActor
final class AudioRelayStatusMenu {
    let model: AudioRelayController
    private(set) var summaryItem = NSMenuItem()
    private(set) var volumeItem = NSMenuItem()
    private(set) var noteItem = NSMenuItem()
    private(set) var volumeView: AudioRelayMenuVolumeView?
    private var chinese = false
    private var summaryView: AudioRelayMenuTextView?
    private var noteView: AudioRelayMenuTextView?

    init(model: AudioRelayController) {
        self.model = model
    }

    func appendItems(to menu: NSMenu, chinese: Bool) {
        self.chinese = chinese
        summaryItem = NSMenuItem(title: "", action: nil, keyEquivalent: "")
        summaryItem.isEnabled = false
        let summary = AudioRelayMenuTextView()
        summaryView = summary
        summaryItem.view = summary
        menu.addItem(summaryItem)

        let view = AudioRelayMenuVolumeView(chinese: chinese, onEditingChanged: { [weak self] editing in
            self?.model.editingVolume = editing
        }) { [weak self] value in
            self?.changeVolume(value)
        }
        volumeView = view
        volumeItem = NSMenuItem()
        volumeItem.view = view
        menu.addItem(volumeItem)

        noteItem = NSMenuItem(title: "", action: nil, keyEquivalent: "")
        noteItem.isEnabled = false
        let note = AudioRelayMenuTextView()
        noteView = note
        noteItem.view = note
        menu.addItem(noteItem)
        update()
    }

    func refresh() async {
        let previousSession = model.status?.session
        await model.refresh(peers: false)
        if previousSession != model.status?.session || model.readIssue != nil {
            // A drag belongs to the session that was visible when it began.
            model.cancelViewTasks()
            if let status = model.status, status.role == "receive", status.phase == "active" {
                model.volume = Double(status.volume)
            }
        }
        update()
    }

    func cancel() {
        model.cancelViewTasks()
    }

    func changeVolume(_ value: Double) {
        guard canAdjustVolume, value.isFinite else { return }
        model.volume = min(1, max(0, value))
        model.volumeChanged()
        update()
    }

    var canAdjustVolume: Bool {
        model.readIssue == nil && model.status?.available == true
            && model.status?.phase == "active" && model.status?.role == "receive"
            && model.status?.session?.count == 16
    }

    private func text(_ zh: String, _ en: String) -> String { chinese ? zh : en }

    func update() {
        defer {
            summaryView?.update(title: summaryItem.title, help: summaryItem.toolTip)
            // AppKit still measures a custom item's title for menu columns.
            summaryItem.title = ""
        }
        let status = model.status
        let receiving = canAdjustVolume
        volumeView?.update(volume: model.volume, enabled: receiving)
        volumeItem.isHidden = !receiving
        noteItem.isHidden = true
        summaryItem.toolTip = nil

        guard model.readIssue == nil else {
            summaryItem.title = text("声音接力：状态不可用", "Audio Relay: Status unavailable")
            return
        }
        guard let status else {
            summaryItem.title = text("声音接力：读取中…", "Audio Relay: Loading…")
            return
        }
        guard status.available else {
            summaryItem.title = text("声音接力：暂不可用", "Audio Relay: Unavailable")
            return
        }
        guard !status.idle, let peer = status.peer, !peer.isEmpty else {
            summaryItem.title = text("声音接力：未开启", "Audio Relay: Off")
            return
        }

        // Keep a malformed or unusually long hostname from expanding the tray.
        let oneLine = peer.components(separatedBy: .whitespacesAndNewlines)
            .filter { !$0.isEmpty }.joined(separator: " ")
        let name = oneLine.count > 28 ? String(oneLine.prefix(27)) + "…" : oneLine
        let direction = status.role == "send" ? "↑" : "↓"
        summaryItem.title = text("接力设备：", "Relay device: ") + name
            + (status.phase == "active" ? " " + direction : "")
        summaryItem.toolTip = (status.role == "send"
            ? text("发送至：", "Sending to: ") : text("接收自：", "Receiving from: ")) + peer

        if status.phase == "active", status.role == "send" {
            showNote(text("在接收端调节音量", "Volume on receiver"))
        } else if status.pending || status.phase == "awaiting_remote_acceptance" {
            showNote(text("等待确认接力", "Waiting for approval"))
        } else if status.phase == "evaluating_network" {
            showNote(text("正在检测连接…", "Checking connection…"))
        } else if status.phase != "active" {
            showNote(text("正在连接…", "Connecting…"))
        }
        if receiving, model.actionIssue != nil {
            showNote(text("音量调整失败，请重试", "Volume change failed. Try again."))
        }
    }

    private func showNote(_ title: String) {
        noteItem.title = ""
        noteView?.update(title: title, help: nil)
        noteItem.isHidden = false
    }
}

/// A fixed-width menu row prevents a desktop hostname from resizing the menu.
@MainActor
private final class AudioRelayMenuTextView: NSView {
    private let label = NSTextField(labelWithString: "")

    init() {
        super.init(frame: NSRect(x: 0, y: 0, width: 180, height: 25))
        label.frame = NSRect(x: 16, y: 3, width: 152, height: 19)
        label.font = .menuFont(ofSize: 13)
        label.textColor = .disabledControlTextColor
        label.maximumNumberOfLines = 1
        label.lineBreakMode = .byTruncatingMiddle
        label.cell?.usesSingleLineMode = true
        addSubview(label)
    }
    required init?(coder: NSCoder) { nil }

    func update(title: String, help: String?) {
        label.stringValue = title
        label.toolTip = help ?? title
        label.setAccessibilityLabel(title)
    }
}

@MainActor
final class AudioRelayMenuVolumeView: NSView {
    private(set) var slider: NSSlider!
    private(set) var muteButton: NSButton!
    private let percentage = NSTextField(labelWithString: "")
    private let onChange: (Double) -> Void
    private var previousVolume = 0.8

    init(chinese: Bool, onEditingChanged: @escaping (Bool) -> Void,
         onChange: @escaping (Double) -> Void) {
        self.onChange = onChange
        super.init(frame: NSRect(x: 0, y: 0, width: 180, height: 32))
        muteButton = NSButton(image: NSImage(), target: self, action: #selector(toggleMute))
        muteButton.isBordered = false
        muteButton.imagePosition = .imageOnly
        muteButton.setAccessibilityLabel(chinese ? "切换接力静音" : "Toggle relay mute")
        muteButton.toolTip = chinese ? "仅调节本机接收的声音" : "Adjusts audio received on this Mac"

        let trackingSlider = AudioRelayMenuSlider(value: 0.8, minValue: 0, maxValue: 1,
                                                  target: self, action: #selector(sliderChanged))
        trackingSlider.onEditingChanged = onEditingChanged
        slider = trackingSlider
        slider.isContinuous = true
        slider.controlSize = .small
        slider.setAccessibilityLabel(chinese ? "声音接力音量" : "Audio Relay volume")
        percentage.font = .monospacedDigitSystemFont(ofSize: 11, weight: .regular)
        percentage.textColor = .secondaryLabelColor
        percentage.alignment = .right

        let row = NSStackView(views: [muteButton, slider, percentage])
        row.orientation = .horizontal
        row.alignment = .centerY
        row.spacing = 5
        row.translatesAutoresizingMaskIntoConstraints = false
        addSubview(row)
        NSLayoutConstraint.activate([
            row.leadingAnchor.constraint(equalTo: leadingAnchor, constant: 16),
            row.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -12),
            row.centerYAnchor.constraint(equalTo: centerYAnchor),
            muteButton.widthAnchor.constraint(equalToConstant: 18),
            muteButton.heightAnchor.constraint(equalToConstant: 24),
            slider.widthAnchor.constraint(greaterThanOrEqualToConstant: 88),
            percentage.widthAnchor.constraint(equalToConstant: 32),
        ])
        update(volume: 0.8, enabled: false)
    }

    required init?(coder: NSCoder) { nil }

    func update(volume: Double, enabled: Bool) {
        let value = volume.isFinite ? min(1, max(0, volume)) : 0
        slider.doubleValue = value
        slider.isEnabled = enabled
        muteButton.isEnabled = enabled
        percentage.stringValue = "\(Int((value * 100).rounded()))%"
        slider.setAccessibilityValueDescription(percentage.stringValue)
        let symbol = value == 0 ? "speaker.slash" : value < 0.5 ? "speaker.wave.1" : "speaker.wave.2"
        muteButton.image = NSImage(systemSymbolName: symbol, accessibilityDescription: nil)
        muteButton.contentTintColor = .secondaryLabelColor
        if value > 0 { previousVolume = value }
    }

    @objc private func sliderChanged() {
        let value = slider.doubleValue
        update(volume: value, enabled: slider.isEnabled)
        onChange(value)
    }

    @objc private func toggleMute() {
        let value = slider.doubleValue > 0 ? 0 : previousVolume
        update(volume: value, enabled: slider.isEnabled)
        onChange(value)
    }
}

@MainActor
private final class AudioRelayMenuSlider: NSSlider {
    var onEditingChanged: ((Bool) -> Void)?

    override func mouseDown(with event: NSEvent) {
        onEditingChanged?(true)
        defer { onEditingChanged?(false) }
        super.mouseDown(with: event)
    }
}

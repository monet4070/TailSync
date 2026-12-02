import SwiftUI
import AppKit
import UserNotifications
import Carbon
import Darwin

private func menuRouteInterfaceLabel(_ interface: String) -> String {
    switch interface {
    case "lan": return "LAN"
    case "iroh": return "Iroh"
    default: return "Tailscale"
    }
}

enum TailSyncWindowPolicy {
    static let standardCollectionBehavior: NSWindow.CollectionBehavior = [
        .moveToActiveSpace,
        .fullScreenAuxiliary,
    ]

    static func configure(_ window: NSWindow) {
        window.isMovableByWindowBackground = false
        window.collectionBehavior = standardCollectionBehavior
        window.level = .normal
    }
}

struct IncomingAudioRequestTracker {
    private var lastPresentedSession: [UInt8]?

    mutating func shouldPresentAudioWindow(for status: ApiClient.AudioStatus?) -> Bool {
        guard let status, status.pending, let session = status.session,
              session != lastPresentedSession else {
            return false
        }
        lastPresentedSession = session
        return true
    }
}

enum SettingsRedirectWindowPolicy {
    static func shouldClose(_ window: NSWindow, customSettingsWindow: NSWindow?) -> Bool {
        guard window !== customSettingsWindow else { return false }
        let title = window.title
        let identifier = window.identifier?.rawValue ?? ""
        // A status item's NSStatusBarWindow is narrow but must stay open.
        let isTinySettingsPlaceholder = window.styleMask.contains(.titled)
            && window.frame.size.width <= 100
        return identifier.contains("Settings") || title == "Settings" || title == "设置"
            || isTinySettingsPlaceholder
    }
}

enum StatusMenuClickPolicy {
    static func opensHistory(for eventType: NSEvent.EventType?, modifiers: NSEvent.ModifierFlags = []) -> Bool {
        guard let eventType else { return false }
        if modifiers.contains(.control) {
            return false
        }
        return eventType != .rightMouseDown && eventType != .rightMouseUp
    }
}

struct UpdateCheckInteraction {
    private var pendingInteractive: Bool?

    mutating func request(interactive: Bool) -> Bool {
        let shouldStart = pendingInteractive == nil
        pendingInteractive = (pendingInteractive ?? false) || interactive
        return shouldStart
    }

    mutating func finish() -> Bool {
        defer { pendingInteractive = nil }
        return pendingInteractive == true
    }
}

enum DaemonShutdownPolicy {
    static let requestWait: TimeInterval = 0.25
    static let gracefulExitWait: TimeInterval = 1.0
    static let terminateWait: TimeInterval = 0.25
    static let pollInterval: TimeInterval = 0.025
    static var maximumWait: TimeInterval { requestWait + gracefulExitWait + terminateWait }
}

enum DaemonLifecyclePolicy {
    static func allowsDaemonActivity(terminationInProgress: Bool) -> Bool {
        !terminationInProgress
    }
}

struct DaemonRecoveryPolicy {
    private(set) var hasResponded = false
    private var consecutiveFailures = 0

    mutating func didLaunch() {
        hasResponded = false
        consecutiveFailures = 0
    }

    mutating func observePing(alive: Bool) -> Bool {
        if alive {
            hasResponded = true
            consecutiveFailures = 0
            return false
        }
        // Startup can wait indefinitely for a Keychain authorization dialog.
        // A denied/cancelled startup must also wait for an explicit app relaunch,
        // instead of automatically asking for the same authorization again.
        guard hasResponded else { return false }
        consecutiveFailures += 1
        return consecutiveFailures >= 2
    }
}

enum RuntimeNotificationPolicy {
    static func arrivalContent(type: String, sourcePeer: String, count: UInt64 = 1) -> UNMutableNotificationContent {
        let key: String = switch type {
        case "lazy": "notice.arrivalLazy"
        case "image": "notice.arrivalImage"
        case "file": "notice.arrivalFile"
        case "text": "notice.arrivalText"
        default: "notice.arrivalContent"
        }
        let content = UNMutableNotificationContent()
        content.title = "TailSync"
        content.body = Loc.t(count > 1 && type != "lazy" ? "notice.arrivalSummary" : key)
            .replacingOccurrences(of: "{peer}", with: sourcePeer)
            .replacingOccurrences(of: "{count}", with: String(count))
        content.sound = nil
        content.interruptionLevel = .passive
        return content
    }

    static func runtimeContent(level: String, code: String? = nil) -> UNMutableNotificationContent {
        let needsAttention = level == "error" || level == "warning"
        let content = UNMutableNotificationContent()
        content.title = "TailSync"
        // Daemon messages may contain clipboard data or file paths; only fixed localized text crosses the OS boundary.
        let key: String = switch code {
        case "clipboardUpdateFailed": "notice.clipboardUpdateFailed"
        case "lazyPasteFailed": "notice.lazyPasteFailed"
        case "fileTransferFailed": "notice.fileTransferFailed"
        case "storageUnavailable": "notice.storageUnavailable"
        case "storageRecovered": "notice.storageRecovered"
        case "storageMoving": "notice.storageMoving"
        default: needsAttention ? "notice.runtimeProblem" : "notice.runtimeUpdate"
        }
        content.body = Loc.t(key)
        content.sound = nil
        content.interruptionLevel = needsAttention ? .active : .passive
        return content
    }

    /// Whether the notification cursor is still usable.
    ///
    /// The daemon buffers a bounded number of notifications. A cursor below the
    /// earliest readable id means events were evicted that this client never saw; a
    /// changed service instance means the daemon restarted and the cursor space was
    /// reset. Both mean the cursor must not be trusted: the client adopts the snapshot
    /// it just received as the new baseline, and the loss is reported instead of
    /// passing silently.
    enum CursorRecovery: Equatable {
        case contiguous
        case daemonRestarted
        case gap(missed: UInt64)
    }

    static func notificationCursorRecovery(
        cursor: UInt64,
        earliestAvailable: UInt64,
        previousServiceInstance: UInt64?,
        serviceInstance: UInt64
    ) -> CursorRecovery {
        if let previous = previousServiceInstance, previous != 0, serviceInstance != 0,
           previous != serviceInstance {
            return .daemonRestarted
        }
        // A zero earliest id means "the daemon reports no window", so the cursor stays
        // authoritative. The snapshot contract makes the field required, so this is a
        // defensive default rather than a path for an older daemon.
        guard earliestAvailable > 1, cursor &+ 1 < earliestAvailable else {
            return .contiguous
        }
        return .gap(missed: earliestAvailable - (cursor &+ 1))
    }
}

enum StatusItemImagePolicy {
    static func image(from cachedImage: NSImage) -> NSImage? {
        guard let image = cachedImage.copy() as? NSImage else { return nil }
        image.size = NSSize(width: 18, height: 18)
        image.isTemplate = false
        return image
    }
}

enum TailSyncAppVersion {
    private static let developmentFallback = "2.3.2"

    static var current: String {
        let info = Bundle.main.infoDictionary
        return (info?["CFBundleShortVersionString"] as? String)
            ?? (info?["CFBundleVersion"] as? String)
            ?? developmentFallback
    }
}

private struct SettingsRedirectView: View {
    var body: some View {
        Color.clear
            .frame(width: 0, height: 0)
            .task { @MainActor in
                for window in NSApp.windows where SettingsRedirectWindowPolicy.shouldClose(
                    window, customSettingsWindow: AppDelegate.settingsWindow
                ) {
                    window.orderOut(nil)
                    window.close()
                }
                if !AppDelegate.isAudioPreview { AppDelegate.showSettings() }
            }
    }
}

@main
struct TailSyncApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) var delegate

    var body: some Scene {
        Settings {
            SettingsRedirectView()
        }
        .commands {
            CommandGroup(replacing: .appSettings) {
                if !AppDelegate.isAudioPreview {
                Button(Loc.shared.lang.hasPrefix("zh") ? "设置…" : "Settings…") {
                    AppDelegate.showSettings()
                }
                .keyboardShortcut(",", modifiers: .command)
                Divider()
                Button(Loc.shared.lang.hasPrefix("zh") ? "历史记录" : "History") {
                    AppDelegate.showHistory()
                }
                .keyboardShortcut("h", modifiers: [.command, .shift])
                Button(Loc.shared.lang.hasPrefix("zh") ? "声音接力" : "Audio Relay") {
                    AppDelegate.showAudio()
                }.keyboardShortcut("a", modifiers: [.command, .shift])
                }
            }
        }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate, UNUserNotificationCenterDelegate {
    static var isAudioMenuPreview: Bool {
        CommandLine.arguments.contains("--audio-menu-preview")
            || Bundle.main.object(forInfoDictionaryKey: "TailSyncAudioMenuPreview") as? Bool == true
    }
    static var isAudioPreview: Bool {
        isAudioMenuPreview || CommandLine.arguments.contains("--audio-preview") || Bundle.main.object(forInfoDictionaryKey: "TailSyncAudioPreview") as? Bool == true
    }
    private let singleInstanceLock = SingleInstanceLock()
    private var ownsSingleInstanceLock = false
    private var statusItem: NSStatusItem!
    private var menu: NSMenu!
    private var menuIsTracking = false
    private var menuNeedsRebuild = false
    private var audioStatusMenu: AudioRelayStatusMenu?
    private var incomingAudioRequestTracker = IncomingAudioRequestTracker()
    private var notificationRuntimeRevision: UInt64 = 0
    private var notificationEventId: UInt64 = 0
    /// Identity of the daemon whose cursor space `notificationEventId` belongs to.
    private var notificationServiceInstance: UInt64?
    private var daemonRecovery = DaemonRecoveryPolicy()
    private var watchdogBackoffSeconds: TimeInterval = 0
    private var watchdogRetryAfter: Date?
    private var daemonBuildInProgress = false
    private var terminationInProgress = false
    private var watchdogCheckRunning = false
    private var activeRouteSummary = ""
    private var activeTransfer: ApiClient.FileProgress?
    private var storageUnavailable = false
    private var syncEnabled = true
    private var shortcutRegistered = false
    private var updateCheckInteraction = UpdateCheckInteraction()
    private var availableUpdateVersion: String?
    private var notificationTask: Task<Void, Never>?
    private var watchdogTimer: Timer?
    private static var historyWC: NSWindowController?
    private static var favoritesWC: NSWindowController?
    private static var settingsWC: NSWindowController?
    static var connectionsWC: NSWindowController?
    static var audioWC: NSWindowController?
    private static var audioMenuPreviewWC: NSWindowController?
    private var audioRequestTask: Task<Void, Never>?
    private static var remotePairingDeepLinkInbox = RemotePairingDeepLinkInbox()
    private static var daemonProcess: Process?
    private static let daemonStopLock = NSLock()

    private var daemonActivityAllowed: Bool {
        DaemonLifecyclePolicy.allowsDaemonActivity(
            terminationInProgress: terminationInProgress
        )
    }

    private func scheduleWatchdogRetry() {
        watchdogBackoffSeconds = min(
            watchdogBackoffSeconds > 0 ? watchdogBackoffSeconds * 2 : 3,
            60
        )
        watchdogRetryAfter = Date().addingTimeInterval(watchdogBackoffSeconds)
        print("[TailSync] daemon watchdog backing off for \(Int(watchdogBackoffSeconds))s")
    }

    private func resetWatchdogBackoff() {
        watchdogBackoffSeconds = 0
        watchdogRetryAfter = nil
    }

    /// Force the process to be UIElement (no Dock icon) at the Carbon/CGRemote level.
    /// This is lower-level than NSApp.setActivationPolicy and works even when
    /// LSUIElement in Info.plist is ignored on newer macOS versions.
    private static func forceAccessory() {
        var psn = ProcessSerialNumber(highLongOfPSN: 0, lowLongOfPSN: UInt32(kCurrentProcess))
        TransformProcessType(&psn, ProcessApplicationTransformState(kProcessTransformToUIElementApplication))
    }

    override init() {
        super.init()
        Self.forceAccessory()
        NSApp.setActivationPolicy(.accessory)
    }

    func applicationWillFinishLaunching(_ notification: Notification) {
        if Self.isAudioPreview { return }
        do {
            guard try singleInstanceLock.acquire() else {
                Self.activateExistingInstance()
                NSApp.terminate(nil)
                return
            }
            ownsSingleInstanceLock = true
        } catch {
            print("[TailSync] could not acquire the single-instance lock: \(error)")
            NSApp.terminate(nil)
        }
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        for url in urls {
            Self.receiveRemotePairingURL(url)
        }
    }

    private static func receiveRemotePairingURL(_ url: URL) {
        guard let link = remotePairingDeepLinkInbox.receive(url) else { return }
        showConnections()
        NotificationCenter.default.post(
            name: .tailSyncRemotePairingInviteReceived,
            object: link
        )
    }

    static func takePendingRemotePairingLink() -> String? {
        remotePairingDeepLinkInbox.takePending()
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        if Self.isAudioPreview {
            let args = CommandLine.arguments
            let scenario = args.firstIndex(of: "--audio-preview-state").flatMap { $0 + 1 < args.count ? args[$0 + 1] : nil } ?? "ready"
            if Self.isAudioMenuPreview {
                audioStatusMenu = AudioRelayStatusMenu(model: AudioRelayController(preview: scenario))
                activeRouteSummary = "Iroh"
                setupStatusItem()
                statusItem.button?.toolTip = "TailSync · 声音菜单预览 / Audio menu preview"
                let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 380, height: 580),
                                      styleMask: [.titled, .closable], backing: .buffered, defer: false)
                window.title = "声音菜单预览"
                let surface = NSView(frame: NSRect(x: 0, y: 0, width: 380, height: 580))
                surface.menu = menu
                let hint = NSTextField(wrappingLabelWithString: "在此窗口内右键查看菜单\n示例设备与音量，不连接或播放声音")
                hint.frame = NSRect(x: 28, y: 460, width: 324, height: 52)
                hint.font = .systemFont(ofSize: 14)
                hint.textColor = .secondaryLabelColor
                surface.addSubview(hint)
                window.contentView = surface
                window.center()
                Self.audioMenuPreviewWC = NSWindowController(window: window)
                window.makeKeyAndOrderFront(nil)
                NSApp.activate(ignoringOtherApps: true)
                return
            }
            let theme = args.firstIndex(of: "--audio-preview-theme").flatMap { $0 + 1 < args.count ? args[$0 + 1] : nil }
                ?? Bundle.main.object(forInfoDictionaryKey: "TailSyncAudioPreviewTheme") as? String
            Task { @MainActor in
                Self.showAudio(controller: AudioRelayController(preview: scenario), themeOverride: theme)
                if Bundle.main.object(forInfoDictionaryKey: "TailSyncAudioPreviewDark") as? Bool == true {
                    Self.audioWC?.window?.appearance = NSAppearance(named: .darkAqua)
                }
            }
            return
        }
        UNUserNotificationCenter.current().delegate = self
        guard ownsSingleInstanceLock else { return }
        Self.forceAccessory()
        NSApp.setActivationPolicy(.accessory)
        // Remove plaintext Quick Look files left by a previous crash before
        // any history window can create a new preview session.
        _ = HistoryPreviewSession.cleanupAtStartup()

        // Set app icon explicitly so notifications show the correct icon
        if let icon = NSImage(contentsOf: Bundle.main.bundleURL
            .appendingPathComponent("Contents/Resources/icon.icns")) {
            NSApp.applicationIconImage = icon
        }

        setupStatusItem()
        configureApplicationMenu()
        launchDaemon()
        requestNotificationPermission()
        startNotificationPoller()
        startAudioRequestObserver()
        startDaemonWatchdog()
        registerSleepWakeNotifications()
        scheduleUpdateCheck()

        GlobalShortcutController.shared.onSyncActivate = { [weak self] in
            Task { @MainActor in
                guard let self, self.daemonActivityAllowed else { return }
                guard let enabled = await ApiClient.shared.toggleSync(), self.daemonActivityAllowed else { return }
                self.syncEnabled = enabled
                self.rebuildMenu()
                NotificationCenter.default.post(
                    name: GlobalShortcutController.syncStateChanged,
                    object: nil,
                    userInfo: ["enabled": enabled]
                )
            }
        }
        GlobalShortcutController.shared.onHistoryActivate = {
            Self.toggleHistory()
        }

        if !OnboardingProgress().dismissed,
           !CommandLine.arguments.contains("--open-settings"),
           !CommandLine.arguments.contains("--open-connections"),
           !CommandLine.arguments.contains("--open-audio") {
            DispatchQueue.main.async {
                if Self.connectionsWC == nil { Self.showOnboarding(resume: true) }
            }
        }

        if CommandLine.arguments.contains("--open-settings") {
            DispatchQueue.main.async {
                Self.showSettings()
            }
        }
        if CommandLine.arguments.contains("--open-audio") {
            DispatchQueue.main.async { Self.showAudio() }
        }
        if CommandLine.arguments.contains("--open-connections") {
            DispatchQueue.main.async {
                Self.showConnections()
            }
        }
    }

    /// Request notification permission for UNUserNotificationCenter (needed
    /// for proper app icon in notifications instead of the generic osascript icon).
    private func requestNotificationPermission() {
        // UserNotifications aborts for an unbundled SwiftPM executable on
        // newer macOS releases. The signed product bundle has a stable identity.
        guard Bundle.main.bundleURL.pathExtension == "app" else {
            print("[TailSync] skipping notifications for unbundled development build")
            return
        }
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) { granted, error in
            if let error = error {
                print("[TailSync] Notification permission error: \(error.localizedDescription)")
            }
        }
    }

    /// Register for macOS sleep/wake notifications to reconnect after sleep.
    private func registerSleepWakeNotifications() {
        let nc = NSWorkspace.shared.notificationCenter
        nc.addObserver(forName: NSWorkspace.willSleepNotification, object: nil, queue: .main) { _ in
            print("[TailSync] system sleeping...")
        }
        nc.addObserver(forName: NSWorkspace.didWakeNotification, object: nil, queue: .main) { [weak self] _ in
            print("[TailSync] system woke up — reconnecting...")
            Task { @MainActor [weak self] in
                guard let self, self.daemonActivityAllowed else { return }
                guard self.daemonRecovery.hasResponded else { return }
                // Give Tailscale time to re-establish its tunnel
                try? await Task.sleep(nanoseconds: 2_000_000_000)
                guard self.daemonActivityAllowed else { return }

                // Cancel stale connection workers and reset clipboard polling
                // before evaluating post-wake health.
                let reconnected = await ApiClient.shared.reconnectPeers()
                guard self.daemonActivityAllowed else { return }
                try? await Task.sleep(nanoseconds: 300_000_000)
                guard self.daemonActivityAllowed else { return }
                let status = await ApiClient.shared.getStatus()
                guard self.daemonActivityAllowed else { return }
                if !reconnected || !status.alive || !status.tcpServerHealthy || !status.clipboardMonitorHealthy {
                    print("[TailSync] daemon unhealthy after wake — restarting")
                    await Self.stopDaemonForRestart()
                    guard self.daemonActivityAllowed else { return }
                    self.launchDaemon()
                } else {
                    print("[TailSync] daemon healthy after wake — peers and clipboard monitor reset")
                }
            }
        }
    }

    /// Background poller: checks for remote clipboard events and shows
    /// notifications even before the History window is opened.
    private func startNotificationPoller() {
        notificationTask?.cancel()
        notificationTask = Task { @MainActor [weak self] in
            guard let self else { return }
            let center = UNUserNotificationCenter.current()
            let delivered = await center.deliveredNotifications()
            // OS boundary: retire only the previous per-history arrival cards, preserving problem notifications.
            let legacyArrivalIDs = delivered.map(\.request.identifier).filter { identifier in
                identifier.hasPrefix("tailsync-") && Int64(identifier.dropFirst("tailsync-".count)) != nil
            }
            center.removeDeliveredNotifications(withIdentifiers: legacyArrivalIDs)
            while !Task.isCancelled {
                guard self.daemonActivityAllowed else { return }
                guard let snapshot = await ApiClient.shared.waitForRuntimeSnapshot(
                    since: self.notificationRuntimeRevision,
                    sinceNotificationId: self.notificationEventId
                ) else {
                    try? await Task.sleep(for: .milliseconds(750))
                    continue
                }
                self.notificationRuntimeRevision = snapshot.revision
                if let audio = try? await ApiClient.shared.audio() {
                    self.presentIncomingAudioRequestIfNeeded(audio)
                }

                // The cursor is only trustworthy while it is still readable. A gap or
                // a daemon restart means this snapshot is the new baseline, and the
                // loss is reported instead of passing silently.
                switch RuntimeNotificationPolicy.notificationCursorRecovery(
                    cursor: self.notificationEventId,
                    earliestAvailable: snapshot.notificationEarliestAvailableId,
                    previousServiceInstance: self.notificationServiceInstance,
                    serviceInstance: snapshot.serviceInstance
                ) {
                case .contiguous:
                    break
                case .daemonRestarted:
                    self.notificationEventId = 0
                case .gap(let missed):
                    self.notificationEventId = snapshot.notificationEarliestAvailableId &- 1
                    print("[TailSync] \(missed) runtime notifications were dropped before this client read them")
                    if Loc.shared.notificationsEnabled,
                       Bundle.main.bundleURL.pathExtension == "app", self.daemonActivityAllowed {
                        let content = UNMutableNotificationContent()
                        content.title = "TailSync"
                        content.body = Loc.t("notice.notificationGap").replacingOccurrences(of: "{count}", with: String(missed))
                        content.sound = nil
                        content.interruptionLevel = .passive
                        let request = UNNotificationRequest(identifier: "tailsync-gap-\(snapshot.serviceInstance)-\(snapshot.notificationEarliestAvailableId)", content: content, trigger: nil)
                        await submitNotification(request)
                    }
                }
                if snapshot.serviceInstance != 0 {
                    self.notificationServiceInstance = snapshot.serviceInstance
                }

                var arrivals: [String: ContractClipboardArrival] = [:]
                for event in snapshot.notifications {
                    self.notificationEventId = max(self.notificationEventId, event.id)
                    guard Loc.shared.notificationsEnabled,
                          Bundle.main.bundleURL.pathExtension == "app",
                          self.daemonActivityAllowed else { continue }
                    if let arrival = event.arrival {
                        arrivals[arrival.source_id] = arrival
                        continue
                    }
                    let content = RuntimeNotificationPolicy.runtimeContent(level: event.level, code: event.code)
                    let request = UNNotificationRequest(
                        identifier: event.code.map { "tailsync-issue-\($0 == "storageRecovered" ? "storageUnavailable" : $0)" }
                            ?? "tailsync-runtime-\(snapshot.serviceInstance)-\(event.id)",
                        content: content,
                        trigger: nil
                    )
                    await submitNotification(request)
                }

                for arrival in arrivals.values {
                    let content = RuntimeNotificationPolicy.arrivalContent(
                        type: arrival.kind, sourcePeer: arrival.source_name, count: arrival.count)
                    if let id = arrival.entry_id { content.userInfo["entry_id"] = id }
                    let request = UNNotificationRequest(
                        identifier: "tailsync-arrival-\(arrival.source_id)", content: content, trigger: nil)
                    await submitNotification(request)
                }
            }
        }
    }

    private func submitNotification(_ request: UNNotificationRequest) async {
        do {
            try await UNUserNotificationCenter.current().add(request)
        } catch {
            // Notification delivery is an external side effect; report failure without retrying a potentially accepted request.
            print("[TailSync] Notification submission failed (\(request.identifier)): \(error.localizedDescription)")
        }
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        Task { @MainActor in Self.showHistory() }
        completionHandler()
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter, willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        // OS presentation boundary: foreground notifications remain in the center without a banner.
        completionHandler([.list])
    }

    func applicationWillTerminate(_ notification: Notification) {
        guard ownsSingleInstanceLock else { return }
        stopBackgroundActivity()
        HistoryPreviewWindowController.shared.shutdown()
        // Remove the status item before the process exits to prevent ghost icons.
        if let item = statusItem {
            NSStatusBar.system.removeStatusItem(item)
            statusItem = nil
        }
        GlobalShortcutController.shared.unregister()
        singleInstanceLock.release()
        ownsSingleInstanceLock = false
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        guard ownsSingleInstanceLock else { return .terminateNow }
        guard !terminationInProgress else { return .terminateLater }
        terminationInProgress = true
        stopBackgroundActivity()
        Task { @MainActor in
            await Self.stopDaemonForRestart()
            NSApp.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }

    @MainActor
    private func presentIncomingAudioRequestIfNeeded(_ status: ApiClient.AudioStatus?) {
        guard daemonActivityAllowed,
              incomingAudioRequestTracker.shouldPresentAudioWindow(for: status) else { return }
        Self.showAudio()
    }

    private func startAudioRequestObserver() {
        audioRequestTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                guard let self, self.daemonActivityAllowed else { return }
                await self.audioStatusMenu?.refresh()
                self.presentIncomingAudioRequestIfNeeded(self.audioStatusMenu?.model.status)
                do { try await Task.sleep(for: .milliseconds(1500)) } catch { return }
            }
        }
    }

    @MainActor private func stopBackgroundActivity() {
        audioStatusMenu?.cancel()
        audioRequestTask?.cancel()
        audioRequestTask = nil
        notificationTask?.cancel()
        notificationTask = nil
        watchdogTimer?.invalidate()
        watchdogTimer = nil
        GlobalShortcutController.shared.onSyncActivate = nil
        GlobalShortcutController.shared.onHistoryActivate = nil
        GlobalShortcutController.shared.unregister()
    }

    private static func activateExistingInstance() {
        let currentPID = ProcessInfo.processInfo.processIdentifier
        let bundleIdentifier = Bundle.main.bundleIdentifier ?? "com.tailsync.app"
        let executableURL = Bundle.main.executableURL?.resolvingSymlinksInPath()
        let existing = NSWorkspace.shared.runningApplications.first { application in
            guard application.processIdentifier != currentPID else { return false }
            if application.bundleIdentifier == bundleIdentifier {
                return true
            }
            return application.executableURL?.resolvingSymlinksInPath() == executableURL
        }
        existing?.activate(options: [.activateIgnoringOtherApps])
    }

    // ── Status Item ─────────────────────────────────────────────

    @MainActor private func setupStatusItem() {
        if audioStatusMenu == nil {
            audioStatusMenu = AudioRelayStatusMenu(model: AudioRelayController())
        }
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)

        if let button = statusItem.button {
            button.image = NSImage(
                systemSymbolName: "doc.on.clipboard",
                accessibilityDescription: "TailSync"
            )
        }

        rebuildMenu()

        // Observe language changes to rebuild the menu
        NotificationCenter.default.addObserver(
            forName: .tailSyncLocaleChanged, object: nil, queue: .main) { _ in
            Task { @MainActor in self.rebuildMenu() }
        }
        NotificationCenter.default.addObserver(
            forName: .tailSyncThemeAssetsChanged, object: nil, queue: .main) { [weak self] _ in
            self?.applyThemeLogo()
        }
        applyThemeLogo()
    }

    private func applyThemeLogo() {
        guard let button = statusItem?.button else { return }
        if let cachedImage = Loc.shared.themeAssetImages["logo"],
           let image = StatusItemImagePolicy.image(from: cachedImage) {
            button.image = image
        } else {
            button.image = NSImage(systemSymbolName: "doc.on.clipboard", accessibilityDescription: "TailSync")
        }
    }

    @MainActor private func rebuildMenu() {
        // Replacing a tracked menu interrupts its embedded slider's drag.
        guard !menuIsTracking else { menuNeedsRebuild = true; return }
        menuNeedsRebuild = false
        let isZh = Loc.shared.lang.hasPrefix("zh")
        menu = NSMenu()
        menu.delegate = self
        if storageUnavailable {
            let warning = NSMenuItem(
                title: isZh ? "存储不可用，文件传输已暂停" : "Storage unavailable - file transfer paused",
                action: nil,
                keyEquivalent: ""
            )
            warning.isEnabled = false
            menu.addItem(warning)
            menu.addItem(.separator())
        }
        if let transfer = activeTransfer, transfer.active {
            let percent = transfer.sent * 100 / max(transfer.total, 1)
            let summary = NSMenuItem(
                title: "\(transfer.completedFiles)/\(transfer.totalFiles) · \(percent)%",
                action: nil,
                keyEquivalent: ""
            )
            summary.isEnabled = false
            menu.addItem(summary)
            let current = NSMenuItem(title: "\(transfer.device)  \(transfer.name)", action: nil, keyEquivalent: "")
            current.isEnabled = false
            menu.addItem(current)
            let stop = NSMenuItem(
                title: isZh ? "停止传输" : "Stop transfer",
                action: #selector(stopTransfer),
                keyEquivalent: ""
            )
            stop.target = self
            stop.isEnabled = transfer.canStop
            menu.addItem(stop)
            menu.addItem(.separator())
        }
        let syncItem = NSMenuItem(
            title: isZh
                ? (syncEnabled ? "暂停同步" : "开启同步")
                : (syncEnabled ? "Pause sync" : "Enable sync"),
            action: #selector(toggleSyncAction),
            keyEquivalent: ""
        )
        syncItem.target = self
        menu.addItem(syncItem)
        menu.addItem(.separator())
        let hItem = NSMenuItem(title: isZh ? "历史记录" : "History",
                                action: #selector(openHistory), keyEquivalent: "")
        hItem.target = self; menu.addItem(hItem)
        let aItem = NSMenuItem(title: isZh ? "声音接力" : "Audio Relay",
                              action: #selector(openAudio), keyEquivalent: "")
        aItem.target = self; menu.addItem(aItem)
        let cItem = NSMenuItem(title: isZh ? "连接与设备" : "Devices & Connections",
                                action: #selector(openConnections), keyEquivalent: "")
        cItem.target = self; menu.addItem(cItem)
        let sItem = NSMenuItem(title: isZh ? "设置" : "Settings",
                                action: #selector(openSettings), keyEquivalent: "")
        sItem.target = self; menu.addItem(sItem)
        let updateItem = NSMenuItem(
            title: availableUpdateVersion.map {
                Loc.t("settings.updateAvailable").replacingOccurrences(of: "{version}", with: $0)
            } ?? Loc.t("menu.checkForUpdates"),
            action: #selector(checkForUpdatesAction),
            keyEquivalent: ""
        )
        updateItem.target = self
        menu.addItem(updateItem)
        if !activeRouteSummary.isEmpty {
            menu.addItem(.separator())
            let routeItem = NSMenuItem(
                title: (isZh ? "当前连接：" : "Current route: ") + activeRouteSummary,
                action: nil,
                keyEquivalent: ""
            )
            routeItem.isEnabled = false
            menu.addItem(routeItem)
        }
        if activeRouteSummary.isEmpty { menu.addItem(.separator()) }
        audioStatusMenu?.appendItems(to: menu, chinese: isZh)
        menu.addItem(.separator())
        let qItem = NSMenuItem(title: isZh ? "退出 TailSync" : "Quit TailSync",
                                action: #selector(quitApp), keyEquivalent: "q")
        qItem.target = self; menu.addItem(qItem)
        // Let AppKit own menu tracking for both mouse buttons. The status bar
        // button's NSControl action mask only handles left-button events.
        statusItem?.menu = menu
    }

    func menuWillOpen(_ menu: NSMenu) {
        // AppKit may report mouseMoved or appKitDefined for a left click here,
        // especially after closing Settings. Right clicks arrive as rightMouseDown.
        let event = NSApp.currentEvent
        if !Self.isAudioMenuPreview,
           StatusMenuClickPolicy.opensHistory(for: event?.type, modifiers: event?.modifierFlags ?? []) {
            menu.cancelTrackingWithoutAnimation()
            Self.showHistory()
            return
        }
        menuIsTracking = true
        if !Self.isAudioMenuPreview {
            Task { @MainActor [weak self] in await self?.audioStatusMenu?.refresh() }
        }
    }

    func menuDidClose(_ menu: NSMenu) {
        menuIsTracking = false
        if menuNeedsRebuild {
            DispatchQueue.main.async { [weak self] in self?.rebuildMenu() }
        }
    }

    @objc private func openHistory() { Self.showHistory() }
    @objc func openConnections() { Self.showConnections() }
    @MainActor @objc func openAudio() { Self.showAudio() }
    @objc func openSettings() { Self.showSettings() }

    func configureApplicationMenu() {
        DispatchQueue.main.async { [weak self] in
            guard let self, let menu = NSApp.mainMenu else { return }
            for item in menu.items {
                if let submenu = item.submenu {
                    for subitem in submenu.items {
                        if subitem.keyEquivalent == "," {
                            subitem.target = self
                            subitem.action = #selector(self.openSettings)
                        }
                    }
                }
            }
        }
    }
    @objc private func checkForUpdatesAction() { scheduleUpdateCheck(interactive: true) }
    @objc private func toggleSyncAction() {
        Task { @MainActor [weak self] in
            guard let self, let enabled = await ApiClient.shared.toggleSync() else { return }
            self.syncEnabled = enabled
            self.rebuildMenu()
        }
    }
    @objc private func stopTransfer() {
        guard let transfer = activeTransfer else { return }
        Task { await ApiClient.shared.cancelFileBatch(transfer.batchId) }
    }

    @objc private func quitApp() {
        NSApp.terminate(nil)
    }

    private func scheduleUpdateCheck(interactive: Bool = false) {
        guard updateCheckInteraction.request(interactive: interactive) else { return }
        Task { @MainActor [weak self] in
            guard let self else { return }
            do {
                let update = try await ApiClient.shared.checkForUpdate()
                let showResult = self.updateCheckInteraction.finish()
                guard self.daemonActivityAllowed else { return }
                if self.availableUpdateVersion != update?.version {
                    self.availableUpdateVersion = update?.version
                    self.rebuildMenu()
                }
                if showResult {
                    if let update {
                        self.presentUpdate(update)
                    } else {
                        self.showUpdateMessage(Loc.t("update.current"))
                    }
                }
            } catch {
                if self.updateCheckInteraction.finish(), self.daemonActivityAllowed {
                    self.showUpdateMessage(error.localizedDescription, error: true)
                }
            }
        }
    }

    private func presentUpdate(_ update: ApiClient.UpdateInfo) {
        let alert = NSAlert()
        alert.alertStyle = .informational
        alert.messageText = Loc.t("update.available")
            .replacingOccurrences(of: "{version}", with: update.version)
        let notes = update.notes?.trimmingCharacters(in: .whitespacesAndNewlines)
        alert.informativeText = notes.flatMap { $0.isEmpty ? nil : $0 }
            ?? Loc.t("update.installPrompt")
        alert.addButton(withTitle: Loc.t("update.install"))
        alert.addButton(withTitle: Loc.t("common.cancel"))

        let visibleWindow = [
            NSApp.keyWindow,
            Self.settingsWC?.window,
            Self.connectionsWC?.window,
            Self.audioWC?.window,
            Self.historyWC?.window,
            Self.favoritesWC?.window,
        ]
            .compactMap { $0 }
            .first(where: { $0.isVisible })
        if let visibleWindow {
            beginUpdateAlert(alert, for: visibleWindow)
        } else {
            Self.showHistory { [weak self] window in
                self?.beginUpdateAlert(alert, for: window)
            }
        }
    }

    private func beginUpdateAlert(_ alert: NSAlert, for parentWindow: NSWindow) {
        alert.beginSheetModal(for: parentWindow) { [weak self] response in
            guard response == .alertFirstButtonReturn else { return }
            Task { @MainActor [weak self] in
                do {
                    _ = try await Self.installAvailableUpdateAndRelaunch()
                } catch {
                    self?.showUpdateMessage(error.localizedDescription, error: true)
                }
            }
        }
    }

    @MainActor
    static func installAvailableUpdateAndRelaunch() async throws -> Bool {
        let tour = GuidedTourController.shared
        guard try await ApiClient.shared.installUpdate() else { return false }
        try tour.preserveAfterUpdate()
        await stopDaemonForRestart()
        try scheduleUpdatedAppRelaunch()
        NSApp.terminate(nil)
        return true
    }

    private func showUpdateMessage(_ message: String, error: Bool = false) {
        let alert = NSAlert()
        alert.alertStyle = error ? .warning : .informational
        alert.messageText = error ? Loc.t("update.failed") : Loc.t("update.title")
        alert.informativeText = message
        alert.addButton(withTitle: "OK")
        alert.runModal()
    }

    // ── Daemon ──────────────────────────────────────────────────

    private func launchDaemon() {
        guard daemonActivityAllowed else { return }
        if let binPath = resolveDaemonPath() {
            startDaemonProcess(binPath)
        } else {
            guard !daemonBuildInProgress else { return }
            print("[TailSync] daemon binary not found, trying cargo build...")
            // Try common locations for Cargo.toml
            let cargoDirs = ["." + "/src-tauri", ".." + "/src-tauri"]
            guard let cargoDirectory = cargoDirs.first(where: {
                FileManager.default.fileExists(atPath: $0 + "/Cargo.toml")
            }) else {
                print("[TailSync] could not find daemon Cargo.toml")
                return
            }
            daemonBuildInProgress = true
            DispatchQueue.global(qos: .utility).async { [weak self] in
                let task = Process()
                task.executableURL = URL(fileURLWithPath: "/usr/bin/env")
                task.arguments = ["cargo", "build"]
                task.currentDirectoryURL = URL(fileURLWithPath: cargoDirectory)
                do {
                    try task.run()
                    task.waitUntilExit()
                    if task.terminationStatus != 0 {
                        print("[TailSync] cargo build exited with status \(task.terminationStatus)")
                    }
                } catch {
                    print("[TailSync] cargo build failed: \(error)")
                }
                DispatchQueue.main.async { [weak self] in
                    guard let self else { return }
                    self.daemonBuildInProgress = false
                    guard self.daemonActivityAllowed else { return }
                    if let found = self.resolveDaemonPath() {
                        self.startDaemonProcess(found)
                    } else {
                        print("[TailSync] could not find or build daemon")
                    }
                }
            }
        }
    }

    private func startDaemonProcess(_ binPath: String) {
        Self.stopDaemon()
        daemonRecovery.didLaunch()
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: binPath).absoluteURL
        var environment = ProcessInfo.processInfo.environment
        environment["TAILSYNC_PARENT_PID"] = String(ProcessInfo.processInfo.processIdentifier)
        environment["TAILSYNC_API_SOCKET"] = ApiClient.apiSocketPathForDaemon()
        environment.removeValue(forKey: "TAILSYNC_API_TOKEN")
        environment["TAILSYNC_API_TOKEN_STDIN"] = "1"
        proc.environment = environment
        if let logHandle = Self.daemonLogHandle() {
            // Share one handle across stdout+stderr so their writes interleave
            // into a single file, exactly like `tailsyncd >log 2>&1`. Previously
            // both went to /dev/null, so a wedged link left no trace to inspect.
            proc.standardOutput = logHandle
            proc.standardError = logHandle
        } else {
            proc.standardOutput = FileHandle.nullDevice
            proc.standardError = FileHandle.nullDevice
        }
        let tokenPipe = Pipe()
        proc.standardInput = tokenPipe
        do {
            try proc.run()
            Self.daemonProcess = proc
            ApiClient.shared.beginDaemonStartup(
                expectedPID: pid_t(proc.processIdentifier),
                isRunning: { proc.isRunning }
            )
            let token = Data("\(ApiClient.shared.capabilityToken)\n".utf8)
            tokenPipe.fileHandleForWriting.write(token)
            tokenPipe.fileHandleForWriting.closeFile()
        } catch {
            tokenPipe.fileHandleForWriting.closeFile()
            print("[TailSync] daemon launch failed: \(error)")
            return
        }
        print("[TailSync] daemon started (pid=\(proc.processIdentifier))")
    }

    /// Open (creating if needed) the daemon log at
    /// `~/Library/Logs/TailSync/tailsyncd.log`, positioned to append. The
    /// daemon's `env_logger` already writes to stderr at `info` by default, so
    /// pointing stderr here captures diagnostics for a wedged link. Returns
    /// `nil` on any filesystem error so the caller falls back to `/dev/null`.
    private static func daemonLogHandle() -> FileHandle? {
        let fileManager = FileManager.default
        guard
            let logsDirectory = fileManager
                .urls(for: .libraryDirectory, in: .userDomainMask)
                .first?
                .appendingPathComponent("Logs/TailSync", isDirectory: true)
        else { return nil }

        do {
            try fileManager.createDirectory(at: logsDirectory, withIntermediateDirectories: true)
        } catch {
            print("[TailSync] could not create daemon log directory: \(error)")
            return nil
        }

        let logURL = logsDirectory.appendingPathComponent("tailsyncd.log")

        // Bound growth: if the log has passed the cap, truncate before reopening
        // so it can't grow without limit across restarts.
        let maxLogBytes: UInt64 = 5 * 1024 * 1024
        if let size = try? fileManager.attributesOfItem(atPath: logURL.path)[.size] as? UInt64,
           size > maxLogBytes {
            try? Data().write(to: logURL)
        }
        if !fileManager.fileExists(atPath: logURL.path) {
            fileManager.createFile(atPath: logURL.path, contents: nil)
        }

        guard let handle = try? FileHandle(forWritingTo: logURL) else {
            print("[TailSync] could not open daemon log at \(logURL.path)")
            return nil
        }
        _ = try? handle.seekToEnd()
        return handle
    }

    /// Ask the daemon to drain its background tasks, then use bounded signal fallbacks.
    private static func stopDaemon() {
        daemonStopLock.lock()
        defer { daemonStopLock.unlock() }
        ApiClient.shared.clearDaemonStartup()
        guard let proc = daemonProcess, proc.isRunning else {
            daemonProcess = nil
            ApiClient.shared.setExpectedDaemonPID(nil)
            return
        }

        let requestFinished = DispatchSemaphore(value: 0)
        Task.detached {
            _ = await ApiClient.shared.requestShutdown()
            requestFinished.signal()
        }
        _ = requestFinished.wait(timeout: .now() + DaemonShutdownPolicy.requestWait)

        waitForDaemonExit(proc, timeout: DaemonShutdownPolicy.gracefulExitWait)
        if proc.isRunning {
            print("[TailSync] daemon did not finish coordinated shutdown — sending SIGTERM")
            proc.terminate()
            waitForDaemonExit(proc, timeout: DaemonShutdownPolicy.terminateWait)
        }
        if proc.isRunning {
            print("[TailSync] daemon did not exit after SIGTERM — sending SIGKILL")
            kill(pid_t(proc.processIdentifier), SIGKILL)
            proc.waitUntilExit()
        }
        daemonProcess = nil
        ApiClient.shared.setExpectedDaemonPID(nil)
    }

    private static func waitForDaemonExit(_ process: Process, timeout: TimeInterval) {
        let deadline = Date().addingTimeInterval(timeout)
        while process.isRunning && Date() < deadline {
            Thread.sleep(forTimeInterval: DaemonShutdownPolicy.pollInterval)
        }
    }

    private static func stopDaemonForRestart() async {
        await Task.detached(priority: .userInitiated) {
            Self.stopDaemon()
        }.value
    }

    private static func scheduleUpdatedAppRelaunch() throws {
        let relaunch = Process()
        relaunch.executableURL = URL(fileURLWithPath: "/bin/sh")
        relaunch.arguments = [
            "-c",
            "sleep 1; exec /usr/bin/open \"$1\"",
            "tailsync-relaunch",
            Bundle.main.bundleURL.path,
        ]
        relaunch.standardOutput = FileHandle.nullDevice
        relaunch.standardError = FileHandle.nullDevice
        try relaunch.run()
    }

    /// Resolve the daemon binary path (same logic as launchDaemon).
    private func resolveDaemonPath() -> String? {
        let bundledPath = Bundle.main.bundlePath + "/Contents/MacOS/tailsyncd"
        var candidates = [bundledPath]
        if let targetDirectory = ProcessInfo.processInfo.environment["CARGO_TARGET_DIR"] {
            candidates.append(targetDirectory + "/debug/tailsync")
        }
        candidates.append(contentsOf: [
            "../../src-tauri/target-macos/debug/tailsync",
            "../src-tauri/target-macos/debug/tailsync",
            "src-tauri/target-macos/debug/tailsync",
            "../../src-tauri/target/debug/tailsync",
            "../src-tauri/target/debug/tailsync",
            "src-tauri/target/debug/tailsync",
        ])
        return candidates.first(where: { FileManager.default.fileExists(atPath: $0) })
    }

    /// Watchdog: restart daemon if it dies or becomes unresponsive.
    private func startDaemonWatchdog() {
        watchdogTimer = Timer.scheduledTimer(withTimeInterval: 3.0, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.daemonActivityAllowed, !self.watchdogCheckRunning else { return }
                if let retryAfter = self.watchdogRetryAfter, Date() < retryAfter { return }
                self.watchdogCheckRunning = true
                defer { self.watchdogCheckRunning = false }
                // Liveness must use the daemon's constant-time ping. A
                // consolidated snapshot also reads storage metadata and may
                // legitimately wait behind a migration or a long database
                // query; it must never be treated as process death.
                let expectedPID = Self.daemonProcess?.processIdentifier
                let alive = await ApiClient.shared.ping()
                guard self.daemonActivityAllowed,
                      Self.daemonProcess?.processIdentifier == expectedPID else { return }
                guard alive else {
                    if self.daemonRecovery.observePing(alive: false) {
                        print("[TailSync] daemon API unresponsive — restarting...")
                        await Self.stopDaemonForRestart()
                        guard self.daemonActivityAllowed else { return }
                        self.launchDaemon()
                        self.scheduleWatchdogRetry()
                    }
                    return
                }
                let firstResponse = !self.daemonRecovery.hasResponded
                _ = self.daemonRecovery.observePing(alive: true)
                self.resetWatchdogBackoff()
                if firstResponse {
                    // Daemon readiness is an IPC boundary; begin bounded theme reads after its first response.
                    NotificationCenter.default.post(name: .tailSyncDaemonReady, object: nil)
                    await Loc.shared.retryThemeCatalogueLoading()
                    guard self.daemonActivityAllowed else { return }
                }
                // A zero revision requests an immediate consolidated snapshot
                // for menu/UI refresh only. Failure here leaves the daemon
                // alone because the independent ping above already succeeded.
                guard let snapshot = await ApiClient.shared.waitForRuntimeSnapshot(since: 0) else {
                    return
                }
                let status = snapshot.status
                guard self.daemonActivityAllowed else { return }
                let transfer = snapshot.progress
                if transfer != self.activeTransfer {
                    self.activeTransfer = transfer
                    self.rebuildMenu()
                }
                let unavailable = snapshot.storage?.available == false
                if unavailable != self.storageUnavailable {
                    self.storageUnavailable = unavailable
                    self.rebuildMenu()
                }
                if snapshot.syncEnabled != self.syncEnabled {
                    guard self.daemonActivityAllowed else { return }
                    self.syncEnabled = snapshot.syncEnabled
                    self.rebuildMenu()
                }
                if !self.shortcutRegistered,
                   let settings = try? await ApiClient.shared.getSettings() {
                    guard self.daemonActivityAllowed else { return }
                    if !self.shortcutRegistered {
                        self.shortcutRegistered = true
                        if case .failure(let error) =
                            GlobalShortcutController.shared.register(
                                syncShortcut: settings.sync_shortcut,
                                historyShortcut: settings.history_shortcut
                            )
                        {
                            print("[TailSync] could not register global shortcuts: \(error)")
                        }
                    }
                }
                let routeSummary = status.activeInterfaces
                    .map(menuRouteInterfaceLabel)
                    .sorted()
                    .joined(separator: " / ")
                if routeSummary != self.activeRouteSummary {
                    self.activeRouteSummary = routeSummary
                    self.rebuildMenu()
                }
                // Health fields remain visible in the snapshot for UI
                // diagnostics, but are deliberately not restart signals here:
                // only the pure process-liveness ping can trigger recovery.
            }
        }
    }

    // ── Windows ─────────────────────────────────────────────────

    static func showHistory(completion: ((NSWindow) -> Void)? = nil) {
        DispatchQueue.main.async {
            let historyWindowController = HistoryWindowController.shared
            Self.forceAccessory()
            if let wc = historyWC, let window = wc.window {
                historyWindowController.attach(window)
                historyWindowController.present()
                completion?(window)
            } else {
                let wc = makeWindow(title: "History", content: HistoryView(),
                                    size: NSSize(width: 400, height: 600),
                                    minSize: NSSize(width: 300, height: 360),
                                    showImmediately: false,
                                    onVisibilityChange: { isVisible in
                                        NotificationCenter.default.post(
                                            name: .tailSyncHistoryWindowVisibilityChanged,
                                            object: nil,
                                            userInfo: ["visible": isVisible]
                                        )
                                    }) {
                    historyWindowController.detach()
                    historyWC = nil
                    Task { @MainActor in
                        HistoryPreviewWindowController.shared.registerHostWindow(
                            nil,
                            for: .history
                        )
                    }
                }
                historyWC = wc
                guard let window = wc.window else { return }
                historyWindowController.attach(window)
                historyWindowController.present()
                completion?(window)
            }
            Task { @MainActor in
                HistoryPreviewWindowController.shared.registerHostWindow(
                    historyWC?.window,
                    for: .history
                )
            }
        }
    }

    static func toggleHistory() {
        DispatchQueue.main.async {
            if historyWC?.window != nil {
                HistoryWindowController.shared.toggle()
            } else {
                showHistory()
            }
        }
    }

    static func showFavorites() {
        DispatchQueue.main.async {
            Self.forceAccessory()
            NSApp.activate(ignoringOtherApps: true)
            if let wc = favoritesWC, let window = wc.window {
                if window.isMiniaturized { window.deminiaturize(nil) }
                window.makeKeyAndOrderFront(nil)
            } else {
                let wc = makeWindow(
                    title: "Favorites",
                    content: HistoryView(collection: "favorites"),
                    size: NSSize(width: 400, height: 600),
                    minSize: NSSize(width: 300, height: 360),
                    onVisibilityChange: { isVisible in
                        NotificationCenter.default.post(
                            name: .tailSyncFavoritesWindowVisibilityChanged,
                            object: nil,
                            userInfo: ["visible": isVisible]
                        )
                    }
                ) {
                    favoritesWC = nil
                    Task { @MainActor in
                        HistoryPreviewWindowController.shared.registerHostWindow(
                            nil,
                            for: .favorites
                        )
                    }
                }
                favoritesWC = wc
            }
            Task { @MainActor in
                HistoryPreviewWindowController.shared.registerHostWindow(
                    favoritesWC?.window,
                    for: .favorites
                )
            }
        }
    }

    static var settingsWindow: NSWindow? {
        settingsWC?.window
    }

    static var connectionsWindow: NSWindow? {
        connectionsWC?.window
    }

    @MainActor static func showAudio(
        controller: AudioRelayController? = nil,
        themeOverride: String? = nil,
        frameAutosaveName: String = "TailSync.AudioRelay.CompactWindow.v1"
    ) {
        Self.forceAccessory()
        NSApp.activate(ignoringOtherApps: true)
        if let window = audioWC?.window {
            if window.isMiniaturized { window.deminiaturize(nil) }
            window.makeKeyAndOrderFront(nil)
        } else {
            audioWC = makeWindow(
                title: Loc.shared.lang == "zh-CN" ? "声音接力" : "Audio Relay",
                content: AudioRelayView(controller: controller, themeOverride: themeOverride).tailSyncThemed(),
                size: NSSize(width: 430, height: 610),
                minSize: NSSize(width: 400, height: 440),
                restoringFrameNamed: frameAutosaveName
            ) {
                audioWC?.window?.saveFrame(usingName: frameAutosaveName)
                audioWC = nil
            }
        }
    }

    static func showConnections() {
        Self.forceAccessory()
        NSApp.activate(ignoringOtherApps: true)
        if let wc = connectionsWC, let window = wc.window {
            if window.isMiniaturized { window.deminiaturize(nil) }
            window.makeKeyAndOrderFront(nil)
        } else {
            let wc = makeWindow(
                title: Loc.t("connections.title"),
                content: ConnectionsView(),
                size: NSSize(width: 520, height: 640),
                minSize: NSSize(width: 440, height: 500)
            ) {
                connectionsWC = nil
            }
            connectionsWC = wc
        }
    }

    static func showOnboarding(resume: Bool = false) {
        GuidedTourController.shared.start(resume: resume)
    }

    static func showSettings() {
        Self.forceAccessory()
        NSApp.activate(ignoringOtherApps: true)
        if let wc = settingsWC, let window = wc.window {
            if window.isMiniaturized { window.deminiaturize(nil) }
            window.makeKeyAndOrderFront(nil)
        } else {
            let wc = makeWindow(title: "Settings", content: SettingsView(),
                                size: NSSize(width: 540, height: 500),
                                minSize: NSSize(width: 380, height: 400)) {
                settingsWC = nil
            }
            settingsWC = wc
        }
    }

    private static func makeWindow<V: View>(
        title: String,
        content: V,
        size: NSSize,
        minSize: NSSize,
        restoringFrameNamed: String? = nil,
        showImmediately: Bool = true,
        onVisibilityChange: ((Bool) -> Void)? = nil,
        onClose: @escaping () -> Void
    ) -> NSWindowController {
        let hosting = NSHostingController(rootView: content)
        let window = NSWindow(contentViewController: hosting)
        window.title = title
        window.styleMask = [.titled, .closable, .miniaturizable, .resizable, .fullSizeContentView]
        window.titlebarAppearsTransparent = true
        TailSyncWindowPolicy.configure(window)
        window.minSize = minSize
        if let frameName = restoringFrameNamed {
            window.setContentSize(size)
            window.setFrameAutosaveName(frameName)
            window.setFrameUsingName(frameName)
            var frame = window.frame
            frame.size.width = max(frame.width, minSize.width)
            frame.size.height = max(frame.height, minSize.height)
            window.setFrame(frame, display: false)
        } else {
            window.setFrameAutosaveName(title + "Window")
            // Set content size AFTER autosave so it overrides any restored tiny frame
            // from a stale UserDefaults entry.
            window.setContentSize(size)
        }
        let wc = TailSyncTransientWindowController(
            window: window,
            onVisibilityChange: onVisibilityChange,
            onClose: onClose
        )
        if showImmediately {
            wc.showWindow(nil)
        }
        return wc
    }
}

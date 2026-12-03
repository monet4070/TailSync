import Foundation
import CoreAudio
import AVFoundation
import CoreGraphics

// C ABI: callbacks only move interleaved Float32 stereo samples through a bounded Rust SPSC ring.
// Capture callback returns samples accepted; playback callback returns samples available.
public typealias PCMCallback = @convention(c) (UnsafeMutableRawPointer?, UnsafeMutablePointer<Float>?, UInt32) -> UInt32

private func property<T>(_ object: AudioObjectID, _ selector: AudioObjectPropertySelector, _ value: inout T) -> OSStatus {
    var address = AudioObjectPropertyAddress(mSelector: selector, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
    var size = UInt32(MemoryLayout<T>.size)
    return withUnsafeMutablePointer(to: &value) { pointer in
        AudioObjectGetPropertyData(object, &address, 0, nil, &size, pointer)
    }
}
private func defaultOutput() -> AudioObjectID {
    var id = AudioObjectID(0)
    _ = property(AudioObjectID(kAudioObjectSystemObject), kAudioHardwarePropertyDefaultOutputDevice, &id)
    return id
}
private func outputDevice(uid: String) -> AudioObjectID {
    var address = AudioObjectPropertyAddress(mSelector: kAudioHardwarePropertyDevices, mScope: kAudioObjectPropertyScopeGlobal, mElement: kAudioObjectPropertyElementMain)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size) == noErr,
          size >= MemoryLayout<AudioObjectID>.size else { return 0 }
    var devices = [AudioObjectID](repeating: 0, count: Int(size) / MemoryLayout<AudioObjectID>.size)
    let result = devices.withUnsafeMutableBytes { AudioObjectGetPropertyData(AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size, $0.baseAddress!) }
    guard result == noErr else { return 0 }
    return devices.first { id in
        var value: CFString = "" as CFString
        return property(id, kAudioDevicePropertyDeviceUID, &value) == noErr && value as String == uid
    } ?? 0
}
protocol AudioEndpoint: AnyObject {
    var rate: Double { get }
    func poll() -> Int32
}

/// Display changes arrive off the audio callback. Keep a quiet interval after
/// the last change rather than resuming between individual lid/mode events.
final class AudioDisplayTransition {
    static let quietInterval: TimeInterval = 0.5
    private let lock = NSLock()
    private var lastChange: TimeInterval?
    private var changing = false
    private var observing = false
    private static let callback: CGDisplayReconfigurationCallBack = { _, flags, context in
        guard let context else { return }
        Unmanaged<AudioDisplayTransition>.fromOpaque(context).takeUnretainedValue()
            .changed(at: ProcessInfo.processInfo.systemUptime, beginning: flags.contains(.beginConfigurationFlag))
    }

    init(observeDisplays: Bool = true) {
        if observeDisplays {
            observing = CGDisplayRegisterReconfigurationCallback(Self.callback,
                Unmanaged.passUnretained(self).toOpaque()) == .success
        }
    }
    func changed(at now: TimeInterval, beginning: Bool = false) {
        lock.lock(); defer { lock.unlock() }
        lastChange = now
        changing = beginning
    }
    func pending(at now: TimeInterval) -> Bool {
        lock.lock(); defer { lock.unlock() }
        return lastChange.map {
            let elapsed = now - $0
            // A missing completion notification must not leave audio silent
            // indefinitely. The normal endpoint checks still govern recovery.
            return elapsed < Self.quietInterval || (changing && elapsed < 10)
        } ?? false
    }
    func pollEvents() {
        // The native control thread has no AppKit event loop. Pump only ready
        // sources so display notifications can arrive without blocking media.
        if observing { CFRunLoopRunInMode(CFRunLoopMode.defaultMode, 0, true) }
    }
    deinit {
        if observing {
            _ = CGDisplayRemoveReconfigurationCallback(Self.callback,
                Unmanaged.passUnretained(self).toOpaque())
        }
    }
}

// The control thread owns this session. Endpoint destruction synchronously stops
// callbacks before another endpoint starts; the callback context remains owned by Rust.
final class AudioSession {
    private var endpoint: AudioEndpoint?
    private let open: () throws -> AudioEndpoint
    private let clock: () -> TimeInterval
    private var recoveryStarted: TimeInterval?
    private var recoveryBudgetStarted: TimeInterval?
    private var settlingSince: TimeInterval?
    private var retryAt: TimeInterval = 0
    private let transition: AudioDisplayTransition?
    private var transitionPaused = false
    private var transitionPauseStarted: TimeInterval?
    private(set) var rate: Double

    init(transition: AudioDisplayTransition? = nil, open: @escaping () throws -> AudioEndpoint,
         clock: @escaping () -> TimeInterval = { ProcessInfo.processInfo.systemUptime }) throws {
        self.open = open; self.clock = clock; self.transition = transition
        let endpoint = try open()
        self.endpoint = endpoint; rate = endpoint.rate
    }
    // 0 = healthy, 1 = temporarily silent/recovering, 2 = rebuilt, negative = terminal.
    func poll() -> Int32 {
        transition?.pollEvents()
        let now = clock()
        if transition?.pending(at: now) == true {
            if !transitionPaused { transitionPauseStarted = now }
            transitionPaused = true
            return 1
        }
        if let started = transitionPauseStarted {
            // Display quiescence is an intentional pause, not a failed reopen.
            let paused = now - started
            recoveryStarted = recoveryStarted.map { $0 + paused }
            recoveryBudgetStarted = recoveryBudgetStarted.map { $0 + paused }
            retryAt += paused
            transitionPauseStarted = nil
        }
        if let started = recoveryStarted {
            // The preceding poll returned "recovering" to Rust before any
            // potentially blocking CoreAudio stop/destroy/open calls. The
            // media thread can now send silence and gate the old callback.
            endpoint = nil
            guard now - (recoveryBudgetStarted ?? started) < 4 else { return -14 }
            guard now >= retryAt else { return 1 }
            retryAt = now + 0.25
            do {
                let next = try open()
                endpoint = next; rate = next.rate; recoveryStarted = nil; settlingSince = now
                transitionPaused = false
                return 2
            } catch { return 1 }
        }
        guard endpoint?.poll() == 0 else {
            invalidate()
            return 1
        }
        if transitionPaused {
            transitionPaused = false
            // Even if the output survived, Rust must discard transition PCM
            // and restart its converter on a fresh generation before resuming.
            return 2
        }
        if let since = settlingSince, now - since >= 1 {
            recoveryBudgetStarted = nil; settlingSince = nil
        }
        return 0
    }
    func invalidate() {
        guard recoveryStarted == nil else { return }
        let now = clock()
        if recoveryBudgetStarted == nil { recoveryBudgetStarted = now }
        settlingSince = nil
        recoveryStarted = now; retryAt = now + 0.1
    }
}

private final class AudioIO: AudioEndpoint {
    let callback: PCMCallback
    let context: UnsafeMutableRawPointer?
    let device: AudioObjectID
    let usesDefaultOutput: Bool
    let scratch = UnsafeMutablePointer<Float>.allocate(capacity: 32768)
    var rate: Double = 48000
    var tap: AudioObjectID = 0
    var aggregate: AudioObjectID = 0
    var proc: AudioDeviceIOProcID?
    var engine: AVAudioEngine?
    var source: AVAudioSourceNode?
    var initialDeviceRate: Double = 0
    var capture = false

    init(callback: @escaping PCMCallback, context: UnsafeMutableRawPointer?, outputUID: String? = nil) {
        self.callback = callback; self.context = context
        usesDefaultOutput = outputUID == nil
        device = outputUID.map { outputDevice(uid: $0) } ?? defaultOutput()
        scratch.initialize(repeating: 0, count: 32768)
        _ = property(device, kAudioDevicePropertyNominalSampleRate, &initialDeviceRate)
    }
    func startPlayback() throws {
        guard device != 0 else { throw NSError(domain: "No default output", code: -1) }
        let engine = AVAudioEngine()
        // Bind each endpoint explicitly. The session reopens system-default
        // endpoints on change; an explicit UID never falls back to another device.
        try engine.outputNode.auAudioUnit.setDeviceID(device)
        let format = AVAudioFormat(standardFormatWithSampleRate: 48000, channels: 2)!
        let scratch = self.scratch, callback = self.callback, context = self.context
        let node = AVAudioSourceNode(format: format) { _, _, frames, buffers in
            let count = min(Int(frames) * 2, 32768)
            let got = min(Int(callback(context, scratch, UInt32(count))), count)
            let list = UnsafeMutableAudioBufferListPointer(buffers)
            for channel in 0..<list.count {
                guard let ptr = list[channel].mData?.assumingMemoryBound(to: Float.self) else { continue }
                for frame in 0..<Int(frames) {
                    let index = frame * 2 + min(channel, 1)
                    ptr[frame] = index < got ? scratch[index] : 0
                }
            }
            return noErr
        }
        engine.attach(node)
        engine.connect(node, to: engine.mainMixerNode, format: format)
        try engine.start()
        self.engine = engine; source = node
    }
    // A tap-only aggregate has no running clock when the output is idle. Keep the
    // selected shared output active with zeros, so the tap supplies real silent
    // buffers before playback starts and while applications are paused. This opens
    // no input device and does not change the default output or system volume.
    func startSilentClock() throws {
        let engine = AVAudioEngine()
        try engine.outputNode.auAudioUnit.setDeviceID(device)
        let format = AVAudioFormat(standardFormatWithSampleRate: 48000, channels: 2)!
        let node = AVAudioSourceNode(format: format) { isSilence, _, _, buffers in
            isSilence.pointee = true
            for buffer in UnsafeMutableAudioBufferListPointer(buffers) {
                if let data = buffer.mData { memset(data, 0, Int(buffer.mDataByteSize)) }
            }
            return noErr
        }
        engine.attach(node)
        engine.connect(node, to: engine.mainMixerNode, format: format)
        try engine.start()
        self.engine = engine; source = node
    }
    @available(macOS 14.2, *)
    func startCapture() throws {
        capture = true
        let description = CATapDescription(stereoGlobalTapButExcludeProcesses: [])
        description.name = "TailSync system audio"
        description.isPrivate = true
        description.muteBehavior = .unmuted
        // Restrict the global stereo mix to the output selected at session start.
        var uid: CFString = "" as CFString
        try check(property(device, kAudioDevicePropertyDeviceUID, &uid))
        description.deviceUID = uid as String
        try check(AudioHardwareCreateProcessTap(description, &tap))
        var format = AudioStreamBasicDescription()
        try check(property(tap, kAudioTapPropertyFormat, &format))
        guard format.mFormatID == kAudioFormatLinearPCM,
              format.mFormatFlags & kAudioFormatFlagIsFloat != 0,
              format.mBitsPerChannel == 32, format.mChannelsPerFrame == 2,
              format.mSampleRate >= 8000, format.mSampleRate <= 192000 else {
            throw NSError(domain: "Unsupported tap PCM format", code: -2)
        }
        rate = format.mSampleRate
        let spec: [String: Any] = [
            kAudioAggregateDeviceNameKey: "TailSync private audio",
            kAudioAggregateDeviceUIDKey: UUID().uuidString,
            kAudioAggregateDeviceIsPrivateKey: true,
            kAudioAggregateDeviceTapAutoStartKey: true,
            kAudioAggregateDeviceTapListKey: [[kAudioSubTapUIDKey: description.uuid.uuidString,
                                             kAudioSubTapDriftCompensationKey: true]]
        ]
        try check(AudioHardwareCreateAggregateDevice(spec as CFDictionary, &aggregate))
        let scratch = self.scratch, callback = self.callback, context = self.context
        try check(AudioDeviceCreateIOProcIDWithBlock(&proc, aggregate, nil) { _, input, _, _, _ in
            let list = UnsafeMutableAudioBufferListPointer(UnsafeMutablePointer(mutating: input))
            guard !list.isEmpty else { return }
            let planar = list.count >= 2 && list[0].mNumberChannels == 1
            let frames = min(Int(list[0].mDataByteSize) / (planar ? 4 : 8), 16384)
            guard let left = list[0].mData?.assumingMemoryBound(to: Float.self) else { return }
            if planar, let right = list[1].mData?.assumingMemoryBound(to: Float.self) {
                for i in 0..<frames { scratch[i*2] = left[i]; scratch[i*2+1] = right[i] }
            } else {
                scratch.update(from: left, count: frames * 2)
            }
            _ = callback(context, scratch, UInt32(frames * 2))
        })
        try startSilentClock()
        try check(AudioDeviceStart(aggregate, proc))
    }
    func check(_ status: OSStatus) throws {
        if status != noErr { throw NSError(domain: "CoreAudio", code: Int(status)) }
    }
    func poll() -> Int32 {
        guard !usesDefaultOutput || defaultOutput() == device else { return -10 }
        var alive: UInt32 = 0
        guard property(device, kAudioDevicePropertyDeviceIsAlive, &alive) == noErr, alive != 0 else { return -11 }
        var currentRate: Double = 0
        guard property(device, kAudioDevicePropertyNominalSampleRate, &currentRate) == noErr,
              currentRate == initialDeviceRate else { return -12 }
        if let engine, !engine.isRunning { return -13 }
        return 0
    }
    deinit {
        if aggregate != 0 {
            _ = AudioDeviceStop(aggregate, proc)
            if let proc { _ = AudioDeviceDestroyIOProcID(aggregate, proc) }
            _ = AudioHardwareDestroyAggregateDevice(aggregate)
        }
        if #available(macOS 14.2, *), tap != 0 { _ = AudioHardwareDestroyProcessTap(tap) }
        engine?.stop()
        scratch.deallocate()
    }
}

@_cdecl("ts_audio_open")
public func audioOpen(_ capture: Int32, _ callback: @escaping PCMCallback, _ context: UnsafeMutableRawPointer?) -> UnsafeMutableRawPointer? {
    do {
        let transition = capture != 0 ? AudioDisplayTransition() : nil
        let session = try AudioSession(transition: transition) {
            let io = AudioIO(callback: callback, context: context)
            if capture != 0 {
                if #available(macOS 14.2, *) { try io.startCapture() }
                else { throw NSError(domain: "Capture requires macOS 14.2", code: -1) }
            } else { try io.startPlayback() }
            return io
        }
        return Unmanaged.passRetained(session).toOpaque()
    } catch {
        fputs("TailSync native audio: \(error)\n", stderr)
        return nil
    }
}
@_cdecl("ts_audio_rate")
public func audioRate(_ pointer: UnsafeMutableRawPointer) -> Double { Unmanaged<AudioSession>.fromOpaque(pointer).takeUnretainedValue().rate }
@_cdecl("ts_audio_poll")
public func audioPoll(_ pointer: UnsafeMutableRawPointer) -> Int32 { Unmanaged<AudioSession>.fromOpaque(pointer).takeUnretainedValue().poll() }
@_cdecl("ts_audio_close")
public func audioClose(_ pointer: UnsafeMutableRawPointer) { Unmanaged<AudioSession>.fromOpaque(pointer).release() }

@_cdecl("ts_audio_recover")
public func audioRecover(_ pointer: UnsafeMutableRawPointer) { Unmanaged<AudioSession>.fromOpaque(pointer).takeUnretainedValue().invalidate() }

@_cdecl("ts_audio_open_output")
public func audioOpenOutput(_ uid: UnsafePointer<CChar>, _ callback: @escaping PCMCallback, _ context: UnsafeMutableRawPointer?) -> UnsafeMutableRawPointer? {
    let outputUID = String(cString: uid)
    do {
        let session = try AudioSession {
            let io = AudioIO(callback: callback, context: context, outputUID: outputUID)
            try io.startPlayback()
            return io
        }
        return Unmanaged.passRetained(session).toOpaque()
    } catch {
        fputs("TailSync selected output: \(error)\n", stderr)
        return nil
    }
}

// Explicit component contract: 48kHz interleaved stereo callbacks and the
// existing open/output/recovery lifecycle. Playback profiles remain in Rust.
@_cdecl("ts_audio_abi_version")
public func tsAudioABIVersion() -> UInt32 { 2 }

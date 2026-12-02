import Foundation
import CoreAudio

private final class RealEndpoint: AudioEndpoint {
    let pointer: UnsafeMutableRawPointer
    var invalidate = false
    var rate: Double { audioRate(pointer) }
    init(uid: String, context: UnsafeMutableRawPointer) throws {
        let callback: PCMCallback = { context, samples, count in
            context?.assumingMemoryBound(to: UInt64.self).pointee += 1
            samples?.update(repeating: 0, count: Int(count))
            return count
        }
        guard let pointer = uid.withCString({ audioOpenOutput($0, callback, context) }) else {
            throw NSError(domain: "Explicit silent playback could not open", code: -1)
        }
        self.pointer = pointer
    }
    func poll() -> Int32 { invalidate ? -13 : audioPoll(pointer) }
    deinit { audioClose(pointer) }
}
@main struct RecoveryPlaybackProbe {
    static func main() throws {
        let devices = MacAudioDevices.outputs()
        guard let initial = devices.first(where: { $0.isDefault }) else { fatalError("No default output") }
        let next = devices.first(where: { $0.id != initial.id }) ?? initial
        let calls = UnsafeMutablePointer<UInt64>.allocate(capacity: 1)
        calls.initialize(to: 0)
        defer { calls.deinitialize(count: 1); calls.deallocate() }
        var target = initial.id
        weak var endpoint: RealEndpoint?
        var opens = 0
        var session: AudioSession? = try AudioSession {
            let io = try RealEndpoint(uid: target, context: UnsafeMutableRawPointer(calls))
            endpoint = io; opens += 1
            return io
        }
        Thread.sleep(forTimeInterval: 0.2)
        precondition(session?.poll() == 0)
        // Inject an engine-reset indication; real native streams are closed and
        // reopened on a second hardware output without altering system default.
        endpoint?.invalidate = true; target = next.id
        precondition(session?.poll() == 1 && endpoint != nil)
        precondition(session?.poll() == 1 && endpoint == nil)
        Thread.sleep(forTimeInterval: 0.12)
        precondition(session?.poll() == 2)
        Thread.sleep(forTimeInterval: 0.2)
        precondition(session?.poll() == 0)
        session = nil
        let defaultUnchanged = MacAudioDevices.outputs().first(where: { $0.isDefault })?.id == initial.id
        precondition(opens == 2 && endpoint == nil && calls.pointee > 0 && defaultUnchanged)
        let result: [String: Any] = ["real_native_opens": opens, "different_hardware_outputs": initial.id != next.id, "silent_callbacks": calls.pointee, "recovery_completed": true, "previous_endpoint_destroyed": true, "system_default_unchanged": defaultUnchanged, "capture": false, "fault": "injected_engine_reset"]
        print(String(data: try JSONSerialization.data(withJSONObject: result, options: [.sortedKeys]), encoding: .utf8)!)
    }
}

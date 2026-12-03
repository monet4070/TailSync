import Foundation

private final class Tracker {
    var live = 0
    var maxLive = 0
    var opens = 0
}
private final class Endpoint: AudioEndpoint {
    let rate: Double
    var status: Int32 = 0
    let tracker: Tracker
    init(_ tracker: Tracker, rate: Double) {
        self.tracker = tracker; self.rate = rate
        tracker.live += 1; tracker.maxLive = max(tracker.maxLive, tracker.live)
    }
    func poll() -> Int32 { status }
    deinit { tracker.live -= 1 }
}
@main struct RecoveryTests {
    static func main() throws {
        try displayTransitionTests()
        var now: TimeInterval = 0
        let tracker = Tracker()
        var current: Endpoint?
        var nextRate: Double = 48000
        var unavailable = false
        let session = try AudioSession(open: {
            tracker.opens += 1
            if unavailable { throw NSError(domain: "test device unavailable", code: -1) }
            let endpoint = Endpoint(tracker, rate: nextRate)
            current = endpoint
            return endpoint
        }, clock: { now })
        precondition(session.poll() == 0 && tracker.opens == 1)
        // External display/lid transitions invalidate the native endpoint. Keep
        // the handle, quiesce the old endpoint, and retry before changing rate.
        current?.status = -10; current = nil
        // Report recovery before destroying an endpoint. The control caller
        // must have an opportunity to gate callbacks and start media silence.
        precondition(session.poll() == 1 && tracker.live == 1)
        nextRate = 44100; now = 0.05
        precondition(session.poll() == 1 && tracker.opens == 1 && tracker.live == 0)
        now = 0.11
        precondition(session.poll() == 2 && session.rate == 44100)
        precondition(session.poll() == 0 && tracker.maxLive == 1)
        now += 1.1; precondition(session.poll() == 0)
        // A stalled tap can be invalidated even while the engine reports healthy.
        current = nil; session.invalidate()
        precondition(session.poll() == 1 && tracker.live == 0)
        now += 0.11; precondition(session.poll() == 2)
        now += 1.1; precondition(session.poll() == 0)
        // Nominal-rate changes and stopped engines use the same bounded recovery.
        for status: Int32 in [-12, -13] {
            current?.status = status; current = nil
            precondition(session.poll() == 1)
            now += 0.11
            precondition(session.poll() == 2 && tracker.maxLive == 1)
            now += 1.1; precondition(session.poll() == 0)
        }
        // Disconnected explicit devices never substitute another endpoint, and
        // repeated failures cannot extend the four-second recovery deadline.
        current?.status = -11; current = nil; unavailable = true
        let started = now
        precondition(session.poll() == 1 && tracker.live == 1)
        now += 0.11
        precondition(session.poll() == 1)
        let attempts = tracker.opens
        precondition(session.poll() == 1 && tracker.opens == attempts)
        now = started + 3.99
        precondition(session.poll() == 1)
        now = started + 4
        precondition(session.poll() == -14 && tracker.live == 0)
        precondition(tracker.maxLive == 1)
        print("PASS: stable endpoint, default-route rebuild, rate change, engine reset, quiescent teardown, bounded retries and unavailable-device failure")
    }

    static func displayTransitionTests() throws {
        var now: TimeInterval = 0
        let tracker = Tracker()
        let transition = AudioDisplayTransition(observeDisplays: false)
        let session = try AudioSession(transition: transition, open: {
            tracker.opens += 1
            return Endpoint(tracker, rate: 48000)
        }, clock: { now })
        precondition(session.poll() == 0 && tracker.opens == 1)
        transition.changed(at: now, beginning: true)
        precondition(session.poll() == 1 && tracker.live == 1)
        now = 1
        precondition(session.poll() == 1, "Do not resume between begin and end display events")
        transition.changed(at: now)
        now = 1.4
        precondition(session.poll() == 1)
        transition.changed(at: now)
        now = 1.8
        precondition(session.poll() == 1, "Repeated changes extend one contiguous quiet interval")
        now = 1.91
        precondition(session.poll() == 2 && tracker.opens == 1)
        precondition(session.poll() == 0 && tracker.live == 1)
        print("PASS: display changes pause one contiguous interval, preserve a healthy endpoint and resume with a fresh generation")
    }
}

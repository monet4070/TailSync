using System.Text.Json;
using TailSync.Native.Core;

internal static class PairingFlowChecks
{
    internal static void Run()
    {
        static void Check(bool condition, string label)
        {
            if (!condition) throw new InvalidOperationException(label);
            Console.WriteLine($"PASS: {label}");
        }

        static JsonElement Parse(string json) => JsonDocument.Parse(json).RootElement.Clone();

        var verification1 = Parse("""
        {
          "pairing_enabled": true,
          "phase": "verification",
          "remaining_seconds": 60,
          "failed_attempts": 0,
          "max_failures": 5,
          "peer": {
            "hostname": "PeerA",
            "address": "192.168.1.10",
            "fingerprint": "fp-a",
            "verification_code": "111111",
            "local_confirmed": false,
            "remote_confirmed": false,
            "session_id": 1
          }
        }
        """);

        var verification2 = Parse("""
        {
          "pairing_enabled": true,
          "phase": "verification",
          "remaining_seconds": 55,
          "failed_attempts": 0,
          "max_failures": 5,
          "peer": {
            "hostname": "PeerB",
            "address": "192.168.1.20",
            "fingerprint": "fp-b",
            "verification_code": "222222",
            "local_confirmed": false,
            "remote_confirmed": false,
            "session_id": 2
          }
        }
        """);

        var cancelled = Parse("""
        {
          "pairing_enabled": false,
          "phase": "cancelled",
          "remaining_seconds": 0,
          "failed_attempts": 0,
          "max_failures": 5,
          "peer": null
        }
        """);

        // 1. Normal manual LAN pairing success enters verification.
        var coordinator = new ManualPairingCoordinator();
        const string attemptA = "b7aa2fdf-0681-46b1-988f-d0e3b7c93ca1";
        const string attemptB = "d085b67d-0f8a-49e6-b2a7-0a57b2fbc550";
        coordinator.BeginStart(attemptA);
        Check(coordinator.Pending && coordinator.AttemptId == attemptA, "manual pairing starts pending with attempt ID");
        Check(coordinator.ResolveStart(attemptA, verification1) == ManualStartSuccessOutcome.Apply && !coordinator.Pending,
            "normal manual LAN start success enters verification");

        // 2. Start fails while cancel is in flight, then cancel also fails -> recovers idle.
        coordinator.BeginStart(attemptA);
        Check(coordinator.BeginCancel() == attemptA && coordinator.Cancelling, "manual cancel starts for active attempt");
        Check(coordinator.FailStart(attemptA) == ManualStartFailureOutcome.DeferredWhileCancelling && !coordinator.Pending,
            "start failure during cancel clears pending flag");
        Check(coordinator.FailCancel(attemptA, default) == ManualCancelFailureOutcome.RecoveredIdle
            && !coordinator.Pending && !coordinator.Cancelling && coordinator.AttemptId is null,
            "cancel failure after start failure recovers idle without getting stuck");

        // 3. Cancel fails while start is still in flight -> stays pending, later start success enters verification.
        coordinator.BeginStart(attemptA);
        Check(coordinator.BeginCancel() == attemptA, "manual cancel starts while dial is active");
        Check(coordinator.FailCancel(attemptA, default) == ManualCancelFailureOutcome.StillPending
            && coordinator.Pending && !coordinator.Cancelling && coordinator.AttemptId == attemptA,
            "cancel failure while start is still running keeps pending state");
        Check(coordinator.ResolveStart(attemptA, verification1) == ManualStartSuccessOutcome.Apply && !coordinator.Pending,
            "start succeeding after failed cancel enters verification");

        // 4. Start succeeds while cancel is in flight, then cancel fails -> restores verification window.
        coordinator.BeginStart(attemptA);
        Check(coordinator.BeginCancel() == attemptA, "manual cancel starts before handshake completes");
        Check(coordinator.ResolveStart(attemptA, verification1) == ManualStartSuccessOutcome.DeferredWhileCancelling && !coordinator.Pending,
            "start success during cancel defers opening window");
        Check(coordinator.FailCancel(attemptA, verification1) == ManualCancelFailureOutcome.RestoreVerificationWindow && !coordinator.Cancelling,
            "cancel failure after start success restores verification window");

        // 5. Stale attempt completions cannot clobber a newer attempt.
        Check(coordinator.BeginCancel() == attemptA, "cancel closes prior attempt");
        Check(coordinator.ResolveCancel(attemptA, cancelled) == ManualCancelSuccessOutcome.Closed, "cancel resolves closed");
        coordinator.BeginStart(attemptB);
        Check(coordinator.FailStart(attemptA) == ManualStartFailureOutcome.Ignored
            && coordinator.ResolveStart(attemptA, verification1) == ManualStartSuccessOutcome.Ignored
            && coordinator.Pending && coordinator.AttemptId == attemptB,
            "stale attempt ID events are ignored");

        // 6. PairingSessionBinding: verification display and cancel bind to the same session;
        // replaced session drops old attempt ID and never falls back to global cancel.
        var binding = new PairingSessionBinding(attemptA);
        binding.ApplyStatus(verification1);
        Check(binding.CancelTarget() == PairingCancelTarget.ForSession(1),
            "verification session #1 binds cancel to session ID 1");

        // Poll updates window to replaced session #2.
        binding.ApplyStatus(verification2);
        Check(binding.AttemptId is null && binding.BoundSessionId == 2
            && binding.CancelTarget() == PairingCancelTarget.ForSession(2),
            "replaced session drops old attempt ID and binds cancel to session ID 2 without global fallback");

        // If backend already replaced session #1 with session #2 when cancelling #1, keep dialog open.
        Check(PairingSessionBinding.ShouldKeepOpenAfterCancel(PairingCancelTarget.ForSession(1), verification2),
            "cancelling superseded session keeps dialog open for replacement session");
        Check(!PairingSessionBinding.ShouldKeepOpenAfterCancel(PairingCancelTarget.ForSession(2), cancelled),
            "cancelling active session closes dialog once backend reports cancelled");
    }
}

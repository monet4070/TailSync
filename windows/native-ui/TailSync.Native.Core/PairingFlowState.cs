using System.Text.Json;

namespace TailSync.Native.Core;

public enum PairingCancelKind
{
    Session,
    ManualAttempt,
    Global,
}

public readonly record struct PairingCancelTarget(
    PairingCancelKind Kind,
    ulong? SessionId = null,
    string? AttemptId = null)
{
    public static PairingCancelTarget ForSession(ulong sessionId) => new(PairingCancelKind.Session, SessionId: sessionId);
    public static PairingCancelTarget ForManualAttempt(string attemptId) => new(PairingCancelKind.ManualAttempt, AttemptId: attemptId);
    public static PairingCancelTarget Global => new(PairingCancelKind.Global);

    public object? ToInvokePayload() => Kind switch
    {
        PairingCancelKind.Session => new { pairingSessionId = SessionId!.Value },
        PairingCancelKind.ManualAttempt => new { pairingAttemptId = AttemptId! },
        _ => null,
    };
}

public enum ManualStartSuccessOutcome
{
    Ignored,
    DeferredWhileCancelling,
    Apply,
}

public enum ManualStartFailureOutcome
{
    Ignored,
    DeferredWhileCancelling,
    ReportFailure,
}

public enum ManualCancelSuccessOutcome
{
    Ignored,
    Closed,
    KeepActiveSession,
}

public enum ManualCancelFailureOutcome
{
    Ignored,
    StillPending,
    RestoreVerificationWindow,
    RecoveredIdle,
}

public static class PairingSnapshotInfo
{
    public static bool HasPeer(JsonElement status) =>
        status.ValueKind == JsonValueKind.Object
        && status.TryGetProperty("peer", out var peer)
        && peer.ValueKind == JsonValueKind.Object;

    public static string ReadPhase(JsonElement status) =>
        status.ValueKind == JsonValueKind.Object
        && status.TryGetProperty("phase", out var phase)
        && phase.ValueKind == JsonValueKind.String
            ? phase.GetString() ?? ""
            : "";

    public static bool IsActiveVerification(JsonElement status) =>
        HasPeer(status) && ReadPhase(status) is "verification" or "waiting_for_peer" or "finalizing";

    public static ulong? ReadSessionId(JsonElement status)
    {
        if (!HasPeer(status)) return null;
        var peer = status.GetProperty("peer");
        return peer.TryGetProperty("session_id", out var sid)
            && sid.ValueKind == JsonValueKind.Number
            && sid.TryGetUInt64(out var parsed)
                ? parsed
                : null;
    }

    public static string? ReadSessionKey(JsonElement status)
    {
        if (!HasPeer(status)) return null;
        var peer = status.GetProperty("peer");
        static string Field(JsonElement obj, string name) =>
            obj.TryGetProperty(name, out var value) && value.ValueKind == JsonValueKind.String
                ? value.GetString() ?? ""
                : "";
        return $"{Field(peer, "fingerprint")}|{Field(peer, "verification_code")}|{Field(peer, "address")}";
    }
}

/// <summary>
/// Tracks manual LAN pairing attempts across concurrent start/cancel IPC calls
/// so async failures restore the true UI state by attempt ID.
/// </summary>
public sealed class ManualPairingCoordinator
{
    public string? AttemptId { get; private set; }
    public bool Pending { get; private set; }
    public bool Cancelling { get; private set; }

    public void BeginStart(string attemptId)
    {
        AttemptId = attemptId;
        Pending = true;
        Cancelling = false;
    }

    public ManualStartSuccessOutcome ResolveStart(string attemptId, JsonElement status)
    {
        if (AttemptId != attemptId) return ManualStartSuccessOutcome.Ignored;
        Pending = false;
        if (!PairingSnapshotInfo.HasPeer(status))
        {
            if (!Cancelling) AttemptId = null;
        }
        return Cancelling
            ? ManualStartSuccessOutcome.DeferredWhileCancelling
            : ManualStartSuccessOutcome.Apply;
    }

    public ManualStartFailureOutcome FailStart(string attemptId)
    {
        if (AttemptId != attemptId) return ManualStartFailureOutcome.Ignored;
        Pending = false;
        if (Cancelling) return ManualStartFailureOutcome.DeferredWhileCancelling;
        AttemptId = null;
        return ManualStartFailureOutcome.ReportFailure;
    }

    public string? BeginCancel()
    {
        if (AttemptId is not { } attemptId || Cancelling) return null;
        Cancelling = true;
        return attemptId;
    }

    public ManualCancelSuccessOutcome ResolveCancel(string attemptId, JsonElement status)
    {
        if (AttemptId != attemptId) return ManualCancelSuccessOutcome.Ignored;
        Cancelling = false;
        Pending = false;
        AttemptId = null;
        return PairingSnapshotInfo.IsActiveVerification(status)
            ? ManualCancelSuccessOutcome.KeepActiveSession
            : ManualCancelSuccessOutcome.Closed;
    }

    public ManualCancelFailureOutcome FailCancel(string attemptId, JsonElement currentStatus)
    {
        if (AttemptId != attemptId) return ManualCancelFailureOutcome.Ignored;
        Cancelling = false;
        if (Pending) return ManualCancelFailureOutcome.StillPending;
        if (PairingSnapshotInfo.IsActiveVerification(currentStatus))
        {
            return ManualCancelFailureOutcome.RestoreVerificationWindow;
        }
        AttemptId = null;
        return ManualCancelFailureOutcome.RecoveredIdle;
    }

    public void ClearIfMatches(string? attemptId)
    {
        if (attemptId != null && AttemptId == attemptId && !Pending && !Cancelling)
        {
            AttemptId = null;
        }
    }
}

/// <summary>
/// Binds verification-code display and Cancel in a pairing dialog to the exact
/// active session. Replaced sessions never reuse an old manual attempt ID and
/// never fall back to a global cancel.
/// </summary>
public sealed class PairingSessionBinding
{
    public string? AttemptId { get; private set; }
    public ulong? BoundSessionId { get; private set; }
    private string? _sessionKey;

    public PairingSessionBinding(string? pairingAttemptId = null)
    {
        AttemptId = pairingAttemptId;
    }

    public void ApplyStatus(JsonElement status)
    {
        var phase = PairingSnapshotInfo.ReadPhase(status);
        if (PairingSnapshotInfo.HasPeer(status))
        {
            var sessionId = PairingSnapshotInfo.ReadSessionId(status);
            var sessionKey = PairingSnapshotInfo.ReadSessionKey(status);
            if (sessionId is { } sid)
            {
                if (BoundSessionId is { } previousSid && previousSid != sid)
                {
                    AttemptId = null;
                }
                else if (BoundSessionId is null && _sessionKey is not null && _sessionKey != sessionKey)
                {
                    AttemptId = null;
                }
                BoundSessionId = sid;
                _sessionKey = sessionKey;
            }
            else
            {
                if (_sessionKey is not null && _sessionKey != sessionKey)
                {
                    AttemptId = null;
                    BoundSessionId = null;
                }
                _sessionKey = sessionKey;
            }
            return;
        }

        if (phase != "handshaking")
        {
            BoundSessionId = null;
            _sessionKey = null;
            if (phase is "cancelled" or "disabled" or "timed_out" or "locked" or "paired")
            {
                AttemptId = null;
            }
        }
    }

    public PairingCancelTarget CancelTarget()
    {
        if (BoundSessionId is { } sid) return PairingCancelTarget.ForSession(sid);
        if (AttemptId is { } attemptId) return PairingCancelTarget.ForManualAttempt(attemptId);
        return PairingCancelTarget.Global;
    }

    public static bool ShouldKeepOpenAfterCancel(PairingCancelTarget target, JsonElement nextStatus) =>
        target.Kind == PairingCancelKind.Session && PairingSnapshotInfo.IsActiveVerification(nextStatus);
}

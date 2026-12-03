import { act, renderHook } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { usePairing } from "./usePairing";

vi.mock("../tailsyncClient", () => ({
  cancelPairing: vi.fn(),
  confirmPairing: vi.fn(),
  enablePairing: vi.fn(),
  getPairingStatus: vi.fn(),
  startPairing: vi.fn(),
}));

vi.mock("../utils/pairingAddress", () => ({
  pairingAddressForPeer: vi.fn(),
}));

import {
  cancelPairing,
  confirmPairing,
  enablePairing,
  getPairingStatus,
  startPairing,
  type PairingStatus,
  type PeerDevice,
} from "../tailsyncClient";
import { pairingAddressForPeer } from "../utils/pairingAddress";

const mockedCancel = vi.mocked(cancelPairing);
const mockedConfirm = vi.mocked(confirmPairing);
const mockedEnable = vi.mocked(enablePairing);
const mockedGetStatus = vi.mocked(getPairingStatus);
const mockedStart = vi.mocked(startPairing);
const mockedAddress = vi.mocked(pairingAddressForPeer);

function makePeer(overrides: Partial<PeerDevice> = {}): PeerDevice {
  return {
    hostname: "MacBook",
    tailscale_ip: "100.64.0.5",
    address: "192.168.1.10",
    online: true,
    enabled: true,
    connection_mode: "auto",
    trusted: false,
    fingerprint: "abcd",
    ...overrides,
  };
}

function makeStatus(overrides: Partial<PairingStatus> = {}): PairingStatus {
  return {
    pairing_enabled: true,
    phase: "waiting",
    remaining_seconds: 60,
    failed_attempts: 0,
    max_failures: 3,
    ...overrides,
  };
}

function flushMicrotasks() {
  return act(async () => {});
}

describe("usePairing", () => {
  beforeEach(() => {
    mockedCancel.mockReset().mockResolvedValue(makeStatus({ phase: "cancelled" }));
    mockedConfirm.mockReset().mockResolvedValue(makeStatus({ phase: "paired" }));
    mockedEnable.mockReset().mockResolvedValue(makeStatus({ phase: "waiting" }));
    mockedGetStatus.mockReset().mockResolvedValue(makeStatus());
    mockedStart.mockReset().mockResolvedValue(makeStatus({ phase: "verification" }));
    mockedAddress.mockReset().mockReturnValue("192.168.1.10");
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("leaves the dialog closed when the backend rejects manual LAN pairing", async () => {
    mockedGetStatus.mockResolvedValue(makeStatus({ pairing_enabled: false }));
    mockedStart.mockRejectedValueOnce(new Error("Invalid LAN address"));
    const { result } = renderHook(() => usePairing({ refreshDevices: vi.fn().mockResolvedValue(undefined) }));
    await flushMicrotasks();
    await act(async () => {
      await expect(result.current.openPairing(makePeer(), true)).rejects.toThrow("Invalid LAN address");
    });
    expect(mockedStart).toHaveBeenCalledWith("192.168.1.10", true, expect.any(String));
    expect(mockedEnable).not.toHaveBeenCalled();
    expect(result.current.pairingOpen).toBe(false);
    expect(result.current.pairingBusy).toBe(false);
  });

  it("cancels an in-flight manual handshake by its ID and ignores a late verification response", async () => {
    let finish!: (status: PairingStatus) => void;
    mockedStart.mockReturnValueOnce(new Promise((resolve) => { finish = resolve; }));
    mockedCancel.mockResolvedValueOnce(makeStatus({ phase: "waiting", pairing_enabled: true }));
    const { result } = renderHook(() => usePairing({ refreshDevices: vi.fn().mockResolvedValue(undefined) }));
    let started!: Promise<void>;
    act(() => { started = result.current.openPairing(makePeer(), true); });
    expect(result.current.manualPairingPending).toBe(true);
    const attemptId = mockedStart.mock.calls[0][2];
    await act(async () => { await result.current.closePairing(); });
    expect(mockedCancel).toHaveBeenCalledWith(attemptId);
    expect(result.current.pairingStatus?.pairing_enabled).toBe(true);
    await act(async () => {
      finish(makeStatus({ phase: "verification", peer: {
        hostname: "MacBook", address: "192.168.1.10", fingerprint: "abcd",
        verification_code: "123456", local_confirmed: false, remote_confirmed: false,
      } }));
      await started;
    });
    expect(result.current.pairingOpen).toBe(false);
    expect(result.current.pairingStatus?.phase).toBe("waiting");
    expect(result.current.manualPairingPending).toBe(false);
    expect(result.current.pairingBusy).toBe(false);
  });

  it("shows the verification code after a manual handshake succeeds", async () => {
    mockedStart.mockResolvedValueOnce(makeStatus({ phase: "verification", peer: {
      hostname: "MacBook", address: "192.168.1.10", fingerprint: "abcd",
      verification_code: "123456", local_confirmed: false, remote_confirmed: false,
    } }));
    const { result } = renderHook(() => usePairing({ refreshDevices: vi.fn().mockResolvedValue(undefined) }));
    await act(async () => { await result.current.openPairing(makePeer(), true); });
    expect(result.current.pairingOpen).toBe(true);
    expect(result.current.pairingStatus?.peer?.verification_code).toBe("123456");
    expect(result.current.manualPairingPending).toBe(false);
  });

  it("opens pairing for a peer, enabling pairing first when it is disabled", async () => {
    mockedGetStatus.mockResolvedValue(makeStatus({ pairing_enabled: false }));
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();

    await act(async () => {
      await result.current.openPairing(makePeer());
    });
    expect(mockedEnable).toHaveBeenCalledTimes(1);
    expect(mockedStart).toHaveBeenCalledWith("192.168.1.10");
    expect(result.current.pairingStatus?.phase).toBe("verification");
    expect(result.current.pairingTarget?.hostname).toBe("MacBook");
    expect(result.current.pairingOpen).toBe(true);
    expect(result.current.pairingBusy).toBe(false);
    expect(result.current.pairingError).toBeNull();
  });

  it("skips enablePairing when pairing is already enabled", async () => {
    mockedGetStatus.mockResolvedValue(makeStatus({ pairing_enabled: true }));
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();

    await act(async () => {
      await result.current.openPairing(makePeer());
    });
    expect(mockedEnable).not.toHaveBeenCalled();
    expect(mockedStart).toHaveBeenCalledWith("192.168.1.10");
  });

  it("does nothing when the peer has no pairing address", async () => {
    mockedAddress.mockReturnValue(null);
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();

    await act(async () => {
      await result.current.openPairing(makePeer());
    });
    expect(mockedStart).not.toHaveBeenCalled();
    expect(result.current.pairingOpen).toBe(false);
    expect(result.current.pairingTarget).toBeNull();
  });

  it("re-syncs the status when starting the handshake fails", async () => {
    mockedStart.mockRejectedValue(new Error("boom"));
    mockedGetStatus.mockResolvedValue(makeStatus({ phase: "waiting" }));
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();

    await act(async () => {
      await result.current.openPairing(makePeer());
    });
    expect(result.current.pairingError).toEqual({ kind: "legacy", text: "Error: boom" });
    expect(result.current.pairingStatus?.phase).toBe("waiting");
    expect(result.current.pairingBusy).toBe(false);
  });

  it("enables pairing from the settings row", async () => {
    mockedEnable.mockResolvedValue(makeStatus({ phase: "waiting" }));
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();

    await act(async () => {
      await result.current.handleEnablePairing();
    });
    expect(mockedEnable).toHaveBeenCalledTimes(1);
    expect(result.current.pairingOpen).toBe(true);
    expect(result.current.pairingBusy).toBe(false);
  });

  it("closes pairing and cancels the handshake", async () => {
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();

    await act(async () => {
      await result.current.handleEnablePairing();
    });
    await act(async () => {
      await result.current.closePairing();
    });
    expect(mockedCancel).toHaveBeenCalledTimes(1);
    expect(result.current.pairingOpen).toBe(false);
    expect(result.current.pairingTarget).toBeNull();
    expect(result.current.pairingBusy).toBe(false);
  });

  it("ignores close requests while a pairing action is in flight", async () => {
    let resolveCancel!: (status: PairingStatus) => void;
    mockedCancel.mockReturnValue(new Promise((resolve) => {
      resolveCancel = resolve;
    }));
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();

    await act(async () => {
      const first = result.current.closePairing();
      const second = result.current.closePairing();
      resolveCancel(makeStatus({ phase: "cancelled" }));
      await first;
      await second;
    });
    expect(mockedCancel).toHaveBeenCalledTimes(1);
    expect(result.current.pairingOpen).toBe(false);
  });

  it("confirms the handshake when a peer is present", async () => {
    mockedGetStatus.mockResolvedValue(makeStatus({
      phase: "verification",
      peer: {
        hostname: "MacBook",
        address: "192.168.1.10",
        fingerprint: "abcd",
        verification_code: "1234",
        local_confirmed: false,
        remote_confirmed: false,
      },
    }));
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();

    await act(async () => {
      await result.current.handlePair();
    });
    expect(mockedConfirm).toHaveBeenCalledTimes(1);
    expect(result.current.pairingStatus?.phase).toBe("paired");
  });

  it("does nothing when confirming without a peer", async () => {
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();

    await act(async () => {
      await result.current.handlePair();
    });
    expect(mockedConfirm).not.toHaveBeenCalled();
  });

  it("polls and auto-opens the dialog during verification", async () => {
    vi.useFakeTimers();
    mockedGetStatus
      .mockResolvedValueOnce(makeStatus({ phase: "waiting" }))
      .mockResolvedValue(makeStatus({
        phase: "verification",
        peer: {
          hostname: "MacBook",
          address: "192.168.1.10",
          fingerprint: "abcd",
          verification_code: "1234",
          local_confirmed: false,
          remote_confirmed: false,
        },
      }));
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();
    expect(result.current.pairingOpen).toBe(false);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    expect(result.current.pairingOpen).toBe(true);
    expect(result.current.pairingStatus?.phase).toBe("verification");
  });

  it("keeps the dialog open while pairing is finalizing", async () => {
    vi.useFakeTimers();
    mockedGetStatus
      .mockResolvedValueOnce(makeStatus({ phase: "waiting" }))
      .mockResolvedValue(makeStatus({
        phase: "finalizing",
        peer: {
          hostname: "MacBook",
          address: "192.168.1.10",
          fingerprint: "abcd",
          verification_code: "1234",
          local_confirmed: true,
          remote_confirmed: true,
        },
      }));
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();
    expect(result.current.pairingOpen).toBe(false);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    expect(result.current.pairingOpen).toBe(true);
    expect(result.current.pairingStatus?.phase).toBe("finalizing");
  });

  it("closes the dialog and refreshes devices once when a pairing completes", async () => {
    vi.useFakeTimers();
    mockedGetStatus
      .mockResolvedValueOnce(makeStatus({
        phase: "verification",
        peer: {
          hostname: "MacBook",
          address: "192.168.1.10",
          fingerprint: "abcd",
          verification_code: "1234",
          local_confirmed: false,
          remote_confirmed: false,
        },
      }))
      .mockResolvedValue(makeStatus({ phase: "paired" }));
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();
    expect(result.current.pairingOpen).toBe(true);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    expect(result.current.pairingOpen).toBe(false);
    expect(result.current.pairingTarget).toBeNull();
    expect(refreshDevices).toHaveBeenCalledTimes(1);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(2000);
    });
    expect(refreshDevices).toHaveBeenCalledTimes(1);
  });

  it("surfaces polling failures in the dialog error", async () => {
    mockedGetStatus.mockRejectedValue(new Error("offline"));
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { result } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();
    expect(result.current.pairingError).toEqual({ kind: "legacy", text: "Error: offline" });
  });

  it("stops polling after unmount", async () => {
    vi.useFakeTimers();
    const refreshDevices = vi.fn().mockResolvedValue(undefined);
    const { unmount } = renderHook(() => usePairing({ refreshDevices }));
    await flushMicrotasks();
    const callsAfterMount = mockedGetStatus.mock.calls.length;

    await act(async () => {
      await unmount();
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(3000);
    });
    expect(mockedGetStatus.mock.calls.length).toBe(callsAfterMount);
  });

  it("recovers idle state when manual start fails and cancel also fails", async () => {
    let rejectStart!: (error: Error) => void;
    let rejectCancel!: (error: Error) => void;
    mockedStart.mockReturnValueOnce(new Promise((_resolve, reject) => { rejectStart = reject; }));
    mockedCancel.mockReturnValueOnce(new Promise((_resolve, reject) => { rejectCancel = reject; }));
    mockedGetStatus.mockResolvedValue(makeStatus({ pairing_enabled: false, phase: "disabled", peer: null }));

    const { result } = renderHook(() => usePairing({ refreshDevices: vi.fn().mockResolvedValue(undefined) }));
    await flushMicrotasks();

    let started!: Promise<void>;
    act(() => { started = result.current.openPairing(makePeer(), true); });
    expect(result.current.manualPairingPending).toBe(true);
    expect(result.current.pairingBusy).toBe(true);

    let cancelled!: Promise<void>;
    act(() => { cancelled = result.current.closePairing(); });
    expect(result.current.manualPairingCancelling).toBe(true);

    // Start rejects while cancel is in flight.
    await act(async () => {
      rejectStart(new Error("dial refused"));
      await started;
    });
    expect(result.current.manualPairingPending).toBe(false);

    // Cancel also rejects -> UI must recover idle and surface the cancel error.
    await act(async () => {
      rejectCancel(new Error("cancel ipc failed"));
      await cancelled;
    });
    expect(result.current.manualPairingPending).toBe(false);
    expect(result.current.manualPairingCancelling).toBe(false);
    expect(result.current.pairingBusy).toBe(false);
    expect(result.current.pairingOpen).toBe(false);
    expect(result.current.manualPairingCancelError).toEqual({ kind: "legacy", text: "Error: cancel ipc failed" });
  });

  it("keeps manual pending when cancel fails while start is in flight and opens verification on start success", async () => {
    let resolveStart!: (status: PairingStatus) => void;
    mockedStart.mockReturnValueOnce(new Promise((resolve) => { resolveStart = resolve; }));
    mockedCancel.mockRejectedValueOnce(new Error("temporary cancel failure"));

    const { result } = renderHook(() => usePairing({ refreshDevices: vi.fn().mockResolvedValue(undefined) }));
    await flushMicrotasks();

    let started!: Promise<void>;
    act(() => { started = result.current.openPairing(makePeer(), true); });

    await act(async () => { await result.current.closePairing(); });
    expect(result.current.manualPairingPending).toBe(true);
    expect(result.current.manualPairingCancelling).toBe(false);
    expect(result.current.pairingBusy).toBe(true);
    expect(result.current.manualPairingCancelError).toEqual({ kind: "legacy", text: "Error: temporary cancel failure" });

    await act(async () => {
      resolveStart(makeStatus({
        phase: "verification",
        peer: {
          hostname: "MacBook",
          address: "192.168.1.10",
          fingerprint: "fp-a",
          verification_code: "123456",
          local_confirmed: false,
          remote_confirmed: false,
          session_id: 5,
        },
      }));
      await started;
    });
    expect(result.current.manualPairingPending).toBe(false);
    expect(result.current.pairingBusy).toBe(false);
    expect(result.current.pairingOpen).toBe(true);
    expect(result.current.pairingStatus?.peer?.verification_code).toBe("123456");
  });

  it("restores verification dialog if manual start succeeds during cancel and cancel fails", async () => {
    let resolveStart!: (status: PairingStatus) => void;
    let rejectCancel!: (error: Error) => void;
    mockedStart.mockReturnValueOnce(new Promise((resolve) => { resolveStart = resolve; }));
    mockedCancel.mockReturnValueOnce(new Promise((_resolve, reject) => { rejectCancel = reject; }));

    const { result } = renderHook(() => usePairing({ refreshDevices: vi.fn().mockResolvedValue(undefined) }));
    await flushMicrotasks();

    let started!: Promise<void>;
    act(() => { started = result.current.openPairing(makePeer(), true); });
    let cancelled!: Promise<void>;
    act(() => { cancelled = result.current.closePairing(); });

    await act(async () => {
      resolveStart(makeStatus({
        phase: "verification",
        peer: {
          hostname: "MacBook",
          address: "192.168.1.10",
          fingerprint: "fp-a",
          verification_code: "654321",
          local_confirmed: false,
          remote_confirmed: false,
          session_id: 6,
        },
      }));
      await started;
    });
    expect(result.current.pairingOpen).toBe(false);

    await act(async () => {
      rejectCancel(new Error("cancel failed"));
      await cancelled;
    });
    expect(result.current.manualPairingPending).toBe(false);
    expect(result.current.manualPairingCancelling).toBe(false);
    expect(result.current.pairingBusy).toBe(false);
    expect(result.current.pairingOpen).toBe(true);
    expect(result.current.pairingError).toEqual({ kind: "legacy", text: "Error: cancel failed" });
  });

  it("binds cancel to the replacement session ID instead of the old attempt ID or global cancel", async () => {
    vi.useFakeTimers();
    mockedStart.mockResolvedValueOnce(makeStatus({
      phase: "verification",
      peer: {
        hostname: "PeerA",
        address: "192.168.1.10",
        fingerprint: "fp-a",
        verification_code: "111111",
        local_confirmed: false,
        remote_confirmed: false,
        session_id: 1,
      },
    }));
    const replacedStatus = makeStatus({
      phase: "verification",
      peer: {
        hostname: "PeerB",
        address: "192.168.1.20",
        fingerprint: "fp-b",
        verification_code: "222222",
        local_confirmed: false,
        remote_confirmed: false,
        session_id: 2,
      },
    });
    mockedGetStatus
      .mockResolvedValueOnce(makeStatus({ pairing_enabled: false, phase: "disabled", peer: null }))
      .mockResolvedValue(replacedStatus);
    mockedCancel.mockResolvedValueOnce(makeStatus({ pairing_enabled: false, phase: "cancelled", peer: null }));

    const { result } = renderHook(() => usePairing({ refreshDevices: vi.fn().mockResolvedValue(undefined) }));
    await flushMicrotasks();

    await act(async () => {
      await result.current.openPairing(makePeer(), true);
    });
    expect(result.current.pairingOpen).toBe(true);
    expect(result.current.pairingStatus?.peer?.verification_code).toBe("111111");

    // Poll replaces session #1 with session #2.
    await act(async () => {
      await vi.advanceTimersByTimeAsync(1000);
    });
    expect(result.current.pairingStatus?.peer?.verification_code).toBe("222222");

    // Cancelling now must target session #2 (never old attempt ID, never global cancel).
    await act(async () => {
      await result.current.closePairing();
    });
    expect(mockedCancel).toHaveBeenCalledWith(undefined, 2);
    expect(result.current.pairingOpen).toBe(false);
  });

  it("keeps verification dialog open when cancelling a superseded session returns the replacement session", async () => {
    mockedStart.mockResolvedValueOnce(makeStatus({
      phase: "verification",
      peer: {
        hostname: "PeerA",
        address: "192.168.1.10",
        fingerprint: "fp-a",
        verification_code: "111111",
        local_confirmed: false,
        remote_confirmed: false,
        session_id: 1,
      },
    }));
    const replacement = makeStatus({
      phase: "verification",
      peer: {
        hostname: "PeerB",
        address: "192.168.1.20",
        fingerprint: "fp-b",
        verification_code: "333333",
        local_confirmed: false,
        remote_confirmed: false,
        session_id: 2,
      },
    });
    mockedCancel.mockResolvedValueOnce(replacement);

    const { result } = renderHook(() => usePairing({ refreshDevices: vi.fn().mockResolvedValue(undefined) }));
    await flushMicrotasks();

    await act(async () => {
      await result.current.openPairing(makePeer(), true);
    });
    await act(async () => {
      await result.current.closePairing();
    });
    expect(mockedCancel).toHaveBeenCalledWith(undefined, 1);
    expect(result.current.pairingOpen).toBe(true);
    expect(result.current.pairingStatus?.peer?.verification_code).toBe("333333");
  });
});

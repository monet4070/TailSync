// Pairing feature hook (T258 extraction from Settings.tsx).
//
// Owns the pairing dialog state machine, the 1s status polling that
// auto-opens the dialog during verification, the dialog focus trap, and
// the enable/start/cancel/confirm handlers. The devices refresh that must
// run after a successful pairing is injected through options so the hook
// stays independent of the settings page's device list.

import { useEffect, useEffectEvent, useRef, useState } from "react";
import {
  cancelPairing,
  confirmPairing,
  enablePairing,
  getPairingStatus,
  startPairing,
  type PairingStatus,
  type PeerDevice,
} from "../tailsyncClient";
import type { PairingPeerStatus } from "../types/localContracts.generated";
import { pairingAddressForPeer } from "../utils/pairingAddress";
import {
  pairingIssueForError,
  pairingIssueForStatus,
  type PairingIssue,
} from "../utils/pairingFailure";

export interface PairingOptions {
  refreshDevices: () => Promise<void>;
}

function isActiveVerification(status: PairingStatus | null): boolean {
  return Boolean(
    status?.peer && ["verification", "waiting_for_peer", "finalizing"].includes(status.phase),
  );
}

function peerSessionKey(peer: PairingPeerStatus): string {
  return `${peer.fingerprint}|${peer.verification_code}|${peer.address}`;
}

export function usePairing(options: PairingOptions) {
  const { refreshDevices } = options;
  const [pairingTarget, setPairingTarget] = useState<PeerDevice | null>(null);
  const [pairingStatus, setPairingStatus] = useState<PairingStatus | null>(null);
  const [pairingOpen, setPairingOpen] = useState(false);
  const [directError, setDirectError] = useState<PairingIssue | null>(null);
  const [statusError, setStatusError] = useState<PairingIssue | null>(null);
  const [manualCancelError, setManualCancelError] = useState<PairingIssue | null>(null);
  const [pairingBusy, setPairingBusy] = useState(false);
  const [manualPairingPending, setManualPairingPending] = useState(false);
  const [manualPairingCancelling, setManualPairingCancelling] = useState(false);
  const manualPairingId = useRef<string | null>(null);
  const cancellingManual = useRef(false);
  const startingManual = useRef(false);
  const manualStartHasPeer = useRef(false);
  const displayedSessionId = useRef<number | null>(null);
  const manualSessionId = useRef<number | null>(null);
  const manualSessionKey = useRef<string | null>(null);
  const latestStatus = useRef<PairingStatus | null>(null);
  const previousPairingPhase = useRef<PairingStatus["phase"] | null>(null);
  const pairingBusyRef = useRef(pairingBusy);
  const pairDialogRef = useRef<HTMLDivElement>(null);
  const previousFocus = useRef<HTMLElement | null>(null);
  // Bumped whenever a direct command starts, so an in-flight poll cannot
  // overwrite the status that command just produced.
  const operationGeneration = useRef(0);
  const refreshDeviceList = useEffectEvent(refreshDevices);

  const setBusy = (value: boolean) => {
    pairingBusyRef.current = value;
    setPairingBusy(value);
  };

  /** Applies a status returned by a command or poll, reconciling session binding. */
  const applyStatus = (status: PairingStatus, fromManualStart = false) => {
    latestStatus.current = status;
    setPairingStatus(status);
    setStatusError(pairingIssueForStatus(status));

    const peer = status.peer ?? null;
    const nextSessionId = peer?.session_id ?? null;
    displayedSessionId.current = nextSessionId;
    if (peer) {
      const nextKey = peerSessionKey(peer);
      if (fromManualStart) {
        manualSessionId.current = nextSessionId;
        manualSessionKey.current = nextKey;
      } else if (manualPairingId.current && !startingManual.current) {
        const replaced =
          (manualSessionId.current !== null && nextSessionId !== manualSessionId.current)
          || (manualSessionId.current === null && nextSessionId !== null)
          || (manualSessionKey.current !== null && nextKey !== manualSessionKey.current);
        if (replaced) {
          manualPairingId.current = null;
          manualSessionId.current = null;
          manualSessionKey.current = null;
          manualStartHasPeer.current = false;
        }
      }
    } else if (!startingManual.current && !cancellingManual.current) {
      manualPairingId.current = null;
      manualSessionId.current = null;
      manualSessionKey.current = null;
      manualStartHasPeer.current = false;
    }
  };

  /** Starts a direct operation: supersedes in-flight polls and older errors. */
  const beginOperation = () => {
    operationGeneration.current += 1;
    setDirectError(null);
    return operationGeneration.current;
  };

  const superseded = (generation: number) => operationGeneration.current !== generation;

  const handleEnablePairing = async () => {
    const generation = beginOperation();
    setManualCancelError(null);
    setBusy(true);
    try {
      const status = await enablePairing();
      if (superseded(generation)) return;
      applyStatus(status);
      setPairingOpen(true);
    } catch (error) {
      if (superseded(generation)) return;
      setDirectError(pairingIssueForError(error));
    } finally {
      if (!superseded(generation)) setBusy(false);
    }
  };

  const openPairing = async (peer: PeerDevice, lanOnly?: boolean) => {
    if (cancellingManual.current || startingManual.current) return;
    const address = pairingAddressForPeer(peer);
    if (!address) return;
    const generation = beginOperation();
    const attemptId = lanOnly ? crypto.randomUUID() : null;
    setManualCancelError(null);
    if (attemptId) {
      manualPairingId.current = attemptId;
      startingManual.current = true;
      manualStartHasPeer.current = false;
      manualSessionId.current = null;
      manualSessionKey.current = null;
    }
    setManualPairingPending(lanOnly === true);
    setPairingTarget(peer);
    if (!lanOnly) setPairingOpen(true);
    setBusy(true);
    try {
      if (!lanOnly && !pairingStatus?.pairing_enabled) {
        const enabled = await enablePairing();
        if (superseded(generation)) return;
        applyStatus(enabled);
      }
      const status = await (attemptId ? startPairing(address, true, attemptId) : startPairing(address));
      if (attemptId) {
        if (manualPairingId.current !== attemptId) return;
        startingManual.current = false;
        manualStartHasPeer.current = isActiveVerification(status);
        applyStatus(status, true);
        setManualPairingPending(false);
        if (!status.peer && !cancellingManual.current) {
          manualPairingId.current = null;
        }
        if (cancellingManual.current) return;
        setPairingOpen(Boolean(status.peer));
        setBusy(false);
        return;
      }
      if (superseded(generation)) return;
      applyStatus(status);
    } catch (error) {
      if (attemptId) {
        if (manualPairingId.current !== attemptId) return;
        startingManual.current = false;
        manualStartHasPeer.current = false;
        manualSessionId.current = null;
        manualSessionKey.current = null;
        setManualPairingPending(false);
        if (cancellingManual.current) return;
        manualPairingId.current = null;
        setPairingOpen(false);
        setPairingTarget(null);
        setBusy(false);
        throw error;
      }
      if (superseded(generation)) return;
      setDirectError(pairingIssueForError(error));
      try {
        const status = await getPairingStatus();
        if (superseded(generation)) return;
        applyStatus(status);
      } catch {
        // Preserve the original pairing error.
      }
    } finally {
      if (!attemptId && !superseded(generation)) {
        setBusy(false);
        setManualPairingPending(false);
      }
    }
  };

  const closePairing = async () => {
    const attemptId = manualPairingId.current;
    if (attemptId && startingManual.current) {
      if (cancellingManual.current) return;
      cancellingManual.current = true;
      setManualPairingCancelling(true);
      setDirectError(null);
      setManualCancelError(null);
      try {
        const status = await cancelPairing(attemptId);
        if (manualPairingId.current !== attemptId) return;
        beginOperation();
        manualPairingId.current = null;
        startingManual.current = false;
        manualStartHasPeer.current = false;
        manualSessionId.current = null;
        manualSessionKey.current = null;
        applyStatus(status);
        setManualPairingPending(false);
        const keepOpen = isActiveVerification(status);
        setPairingOpen(keepOpen);
        if (!keepOpen) setPairingTarget(null);
        setBusy(false);
      } catch (error) {
        if (manualPairingId.current !== attemptId) return;
        const issue = pairingIssueForError(error);
        setDirectError(issue);
        if (startingManual.current) {
          setManualCancelError(issue);
        } else if (manualStartHasPeer.current && isActiveVerification(latestStatus.current)) {
          setManualPairingPending(false);
          setPairingOpen(true);
          setBusy(false);
        } else {
          manualPairingId.current = null;
          manualStartHasPeer.current = false;
          manualSessionId.current = null;
          manualSessionKey.current = null;
          setManualPairingPending(false);
          setPairingOpen(false);
          setPairingTarget(null);
          setBusy(false);
          cancellingManual.current = false;
          setManualPairingCancelling(false);
          const generation = operationGeneration.current;
          try {
            const refreshed = await getPairingStatus();
            if (!superseded(generation) && !startingManual.current && !cancellingManual.current) {
              applyStatus(refreshed);
              if (isActiveVerification(refreshed)) {
                setPairingOpen(true);
              } else {
                setManualCancelError(issue);
              }
            }
          } catch {
            if (!superseded(generation)) setManualCancelError(issue);
          }
          return;
        }
      } finally {
        cancellingManual.current = false;
        setManualPairingCancelling(false);
      }
      return;
    }
    if (pairingBusyRef.current) return;
    const sessionId = displayedSessionId.current;
    const generation = beginOperation();
    setManualCancelError(null);
    setBusy(true);
    try {
      const status = sessionId !== null
        ? await cancelPairing(undefined, sessionId)
        : attemptId
          ? await cancelPairing(attemptId)
          : await cancelPairing();
      if (superseded(generation)) return;
      applyStatus(status);
      const keepOpen = sessionId !== null && isActiveVerification(status);
      if (keepOpen) {
        setPairingOpen(true);
      } else {
        manualPairingId.current = null;
        manualSessionId.current = null;
        manualSessionKey.current = null;
        manualStartHasPeer.current = false;
        setPairingOpen(false);
        setPairingTarget(null);
      }
    } catch (error) {
      if (superseded(generation)) return;
      setDirectError(pairingIssueForError(error));
    } finally {
      if (!superseded(generation)) setBusy(false);
    }
  };

  const handlePair = async () => {
    if (!pairingStatus?.peer) return;
    const generation = beginOperation();
    setBusy(true);
    try {
      const status = await confirmPairing();
      if (superseded(generation)) return;
      applyStatus(status);
    } catch (error) {
      if (superseded(generation)) return;
      setDirectError(pairingIssueForError(error));
    } finally {
      if (!superseded(generation)) setBusy(false);
    }
  };

  // Dialog focus trap: capture focus on open, restore it on close.
  useEffect(() => {
    if (!pairingOpen) return;
    const dialog = pairDialogRef.current;
    if (!dialog) return;
    previousFocus.current = document.activeElement as HTMLElement | null;
    const focusableSelector = [
      "button:not([disabled])",
      "[href]",
      "input:not([disabled])",
      "select:not([disabled])",
      "textarea:not([disabled])",
      "[tabindex]:not([tabindex='-1'])",
    ].join(",");
    const focusFirst = () => {
      const focusable = dialog.querySelectorAll<HTMLElement>(focusableSelector);
      (focusable[0] ?? dialog).focus();
    };
    const frame = window.requestAnimationFrame(focusFirst);
    const handleKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        event.preventDefault();
        void closePairing();
        return;
      }
      if (event.key !== "Tab") return;
      const focusable = [...dialog.querySelectorAll<HTMLElement>(focusableSelector)];
      if (focusable.length === 0) {
        event.preventDefault();
        dialog.focus();
        return;
      }
      const first = focusable[0];
      const last = focusable[focusable.length - 1];
      if (event.shiftKey && document.activeElement === first) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && document.activeElement === last) {
        event.preventDefault();
        first.focus();
      }
    };
    document.addEventListener("keydown", handleKeyDown);
    return () => {
      window.cancelAnimationFrame(frame);
      document.removeEventListener("keydown", handleKeyDown);
      previousFocus.current?.focus();
      previousFocus.current = null;
    };
  }, [pairingOpen]);

  // Status polling: keeps the dialog in sync and refreshes the device list
  // the moment a pairing completes.
  useEffect(() => {
    let active = true;
    const poll = async () => {
      // A direct command owns the pairing state while it runs; polling it
      // would race the command's own response.
      if (pairingBusyRef.current || cancellingManual.current) return;
      const generation = operationGeneration.current;
      try {
        const status = await getPairingStatus();
        if (!active) return;
        if (superseded(generation) || pairingBusyRef.current || cancellingManual.current) return;
        applyStatus(status);
        if (status.peer && ["verification", "waiting_for_peer", "finalizing"].includes(status.phase)) {
          setPairingOpen(true);
        }
        if (status.phase === "paired" && previousPairingPhase.current !== "paired") {
          manualPairingId.current = null;
          setPairingOpen(false);
          setPairingTarget(null);
          setDirectError(null);
          void refreshDeviceList();
        }
        previousPairingPhase.current = status.phase;
      } catch (error) {
        if (!active || superseded(generation) || pairingBusyRef.current || cancellingManual.current) return;
        setStatusError(pairingIssueForError(error));
      }
    };
    void poll();
    const timer = window.setInterval(poll, 1000);
    return () => {
      active = false;
      window.clearInterval(timer);
    };
  }, []);

  return {
    pairingTarget,
    pairingStatus,
    pairingOpen: pairingOpen && !manualPairingCancelling,
    pairingError: directError ?? statusError,
    pairingBusy: pairingBusy || manualPairingCancelling,
    manualPairingPending,
    manualPairingCancelling,
    manualPairingCancelError: !pairingOpen ? manualCancelError : null,
    pairDialogRef,
    handleEnablePairing,
    openPairing,
    closePairing,
    handlePair,
  };
}

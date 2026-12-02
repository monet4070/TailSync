import { Activity, Grid2X2, RefreshCw, Trash2, Wifi } from "lucide-react";
import { useEffect, useState } from "react";
import {
  probePeerAddress,
  type PeerDevice,
  type PeerRoute,
  type PendingPairingSummary,
} from "../../tailsyncClient";
import { useI18n } from "../../hooks/useI18n";
import { StableIpcError } from "../../utils/stableIpcError";
import { pairingIssueText } from "../../utils/pairingFailure";
import { DEMO_PEER_HOST } from "../../onboarding/demo";
import guide from "../../../../shared/onboarding/guide.json";
import { readTour, TOUR_EVENT } from "../../onboarding/tourState";
import { pairingAddressForPeer } from "../../utils/pairingAddress";
import { routeSupportsLatencyTest } from "../../utils/peerRoute";
import { RemotePairingPanel } from "./RemotePairingPanel";
import {
  peerCanSync,
  routeInterfaceLabel,
} from "./SettingsFormatters";
import type { SettingsConnectionsSectionProps } from "./SettingsSectionTypes";

// Reuse the normal authenticated pairing/forget actions. A recovery note itself
// never becomes a trusted/online device row.
function pendingPeer(summary: PendingPairingSummary): PeerDevice {
  return { hostname: summary.hostname, address: summary.address, tailscale_ip: "",
    connection_mode: summary.interface, fingerprint: summary.fingerprint,
    trusted: false, enabled: false, online: false };
}

export function SettingsConnectionsSection({
  settings,
  t,
  devices,
  devicesLoading,
  devicesError,
  pairingStatus,
  pairingBusy,
  connectionTests,
  refreshDevices,
  handleConnectionMode,
  closePairing,
  handleEnablePairing,
  handleTestConnection,
  handlePeerToggle,
  handleForget,
  openPairing,
  manualPairingPending,
  manualPairingCancelling,
  manualPairingCancelError,
  remotePairing,
  defaultExpandedRemotePairing = false,
}: SettingsConnectionsSectionProps) {
  const { locale } = useI18n();
  const [demoActive, setDemoActive] = useState(() => readTour().active);
  const [demoStage, setDemoStage] = useState(0);
  const [demoLatency, setDemoLatency] = useState<number | null>(null);
  const [demoPaired, setDemoPaired] = useState(false);
  const [demoSyncEnabled, setDemoSyncEnabled] = useState(true);
  const [manualLanIp, setManualLanIp] = useState("");
  const [manualProbeBusy, setManualProbeBusy] = useState(false);
  const [manualProbeNotice, setManualProbeNotice] = useState<{ text: string; error: boolean } | null>(null);
  const demo = (key: keyof typeof guide.ui) => guide.ui[key][locale.startsWith("zh") ? "zh-CN" : "en"];

  const reportManualLanError = (error: unknown) => {
    let text = error instanceof Error ? error.message : String(error);
    if (error instanceof StableIpcError) {
      if (error.code === "invalid_argument") text = t("settings.manualLanInvalid");
      if (error.code === "not_found") text = t("settings.manualLanNotFound");
    }
    setManualProbeNotice({ text, error: true });
  };

  const handleProbeManualLanIp = async () => {
    const trimmed = manualLanIp.trim();
    if (!trimmed || manualProbeBusy || pairingBusy || demoActive) return;
    setManualProbeBusy(true);
    setManualProbeNotice(null);
    try {
      const found = await probePeerAddress(trimmed);
      let summary = t("settings.probeLanFound")
        .replace("{hostname}", found.hostname)
        .replace("{address}", found.address);
      if (found.latency_ms != null) {
        summary += ` · ${found.latency_ms} ms`;
      }
      setManualProbeNotice({ text: summary, error: false });
      await refreshDevices();
    } catch (error) {
      reportManualLanError(error);
    } finally {
      setManualProbeBusy(false);
    }
  };

  const handlePairManualLanIp = async () => {
    const trimmed = manualLanIp.trim();
    if (!trimmed || pairingBusy || manualProbeBusy || demoActive) return;
    setManualProbeNotice(null);
    try {
      await openPairing({
        hostname: trimmed,
        address: trimmed,
        tailscale_ip: "",
        connection_mode: "lan",
        fingerprint: "",
        trusted: false,
        enabled: true,
        online: false,
      }, true);
    } catch (error) {
      reportManualLanError(error);
    }
  };
  useEffect(() => {
    const sync = () => setDemoActive(readTour().active);
    window.addEventListener(TOUR_EVENT, sync);
    window.addEventListener("storage", sync);
    return () => { window.removeEventListener(TOUR_EVENT, sync); window.removeEventListener("storage", sync); };
  }, []);
  return (
    <section className="setting-group connection-group">
      <div className="setting-group-header section-header-with-action">
        <div>
          <h3>{t("settings.connectionsTitle")}</h3>
          <p>{t("settings.connectionsDescription")}</p>
        </div>
        <button
          type="button"
          className="icon-button"
          onClick={() => void refreshDevices()}
          disabled={devicesLoading}
          title={t("settings.refreshDevices")}
          aria-label={t("settings.refreshDevices")}
        >
          <RefreshCw className={devicesLoading ? "spin" : ""} size={16} strokeWidth={1.7} aria-hidden="true" />
        </button>
      </div>

      <div className="setting-row connection-mode-row">
        <div className="setting-row-info">
          <span>{t("settings.connectionMode")}</span>
          <small>{t("settings.connectionModeDescription")}</small>
        </div>
      </div>

      <div data-tour="connection-mode" className="connection-mode" role="radiogroup" aria-label={t("settings.connectionMode")}>
        <button
          type="button"
          className={settings.connection_mode === "auto" ? "active" : ""}
          onClick={() => void handleConnectionMode("auto")}
          role="radio"
          aria-checked={settings.connection_mode === "auto"}
        >
          {t("settings.modeAuto")}
        </button>
        <button
          type="button"
          className={settings.connection_mode === "lan_only" ? "active" : ""}
          onClick={() => void handleConnectionMode("lan_only")}
          role="radio"
          aria-checked={settings.connection_mode === "lan_only"}
        >
          <Wifi size={15} strokeWidth={1.7} aria-hidden="true" />
          {t("settings.modeLan")}
        </button>
        <button
          type="button"
          className={settings.connection_mode === "iroh_only" ? "active" : ""}
          onClick={() => void handleConnectionMode("iroh_only")}
          role="radio"
          aria-checked={settings.connection_mode === "iroh_only"}
        >
          {t("settings.modeIroh")}
        </button>
        <button
          type="button"
          className={settings.connection_mode === "tailscale_only" ? "active" : ""}
          onClick={() => void handleConnectionMode("tailscale_only")}
          role="radio"
          aria-checked={settings.connection_mode === "tailscale_only"}
        >
          <Grid2X2 size={15} strokeWidth={1.7} aria-hidden="true" />
          Tailscale
        </button>
      </div>

      <div data-tour="pairing" className="pairing-window-row">
        <div>
          <strong>{t("settings.devicePairing")}</strong>
          <span>
            {pairingStatus?.pairing_enabled
              ? `${t("settings.waiting")} · ${pairingStatus.remaining_seconds}s · ${pairingStatus.failed_attempts}/${pairingStatus.max_failures}`
              : t("settings.pairingClosed")}
          </span>
        </div>
        <button
          type="button"
          className={pairingStatus?.pairing_enabled ? "pairing-window-close" : "pair-device-action"}
          disabled={pairingBusy}
          onClick={() => pairingStatus?.pairing_enabled ? void closePairing() : void handleEnablePairing()}
        >
          {t(pairingStatus?.pairing_enabled
            ? "settings.closePairing"
            : "settings.allowPairing")}
        </button>
      </div>

      {!demoActive && ["auto", "lan_only"].includes(settings.connection_mode) && (
        <div className="pairing-window-row manual-lan-row">
          <div>
            <strong>{t("settings.manualLanTitle")}</strong>
            <span>{t("settings.manualLanDescription")}</span>
            {manualProbeNotice && (
              <small role={manualProbeNotice.error ? "alert" : "status"}>
                {manualProbeNotice.text}
              </small>
            )}
          </div>
          <div className="device-actions">
            <input
              type="text"
              value={manualLanIp}
              onChange={(event) => setManualLanIp(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter") {
                  event.preventDefault();
                  void handleProbeManualLanIp();
                }
              }}
              placeholder={t("settings.manualLanPlaceholder")}
              aria-label={t("settings.manualLanTitle")}
              disabled={manualProbeBusy || pairingBusy}
            />
            <button
              type="button"
              className="pairing-window-close"
              disabled={manualProbeBusy || pairingBusy || !manualLanIp.trim()}
              onClick={() => void handleProbeManualLanIp()}
            >
              {t("settings.probeLanIp")}
            </button>
            <button
              type="button"
              className="pair-device-action"
              disabled={manualProbeBusy || pairingBusy || !manualLanIp.trim()}
              onClick={() => void handlePairManualLanIp()}
            >
              {t("settings.pairByIp")}
            </button>
          </div>
        </div>
      )}

      {manualPairingPending && (
        <div className="pairing-window-row">
          <span role="status">{t("settings.secureHandshake")}</span>
          {manualPairingCancelError && <span role="alert">{pairingIssueText(manualPairingCancelError, t)}</span>}
          <button type="button" className="pairing-window-close" disabled={manualPairingCancelling}
            onClick={() => void closePairing()}>{t("settings.cancel")}</button>
        </div>
      )}
      {!manualPairingPending && manualPairingCancelError && !manualProbeNotice && (
        <div className="pairing-window-row">
          <span role="alert">{pairingIssueText(manualPairingCancelError, t)}</span>
        </div>
      )}
      {pairingStatus?.pending_store_unavailable && <p role="alert">{t("settings.pendingStoreUnavailable")}</p>}
      {(pairingStatus?.pending ?? []).map((pending) => (
        <div key={pending.hostname} className="pairing-window-row" role="status">
          <div><strong>{pending.hostname}</strong><span>{t(pending.locally_trusted ? "settings.pendingPeerCompletion" : "settings.pendingPairing")}</span>
            <small>{pending.fingerprint}</small></div>
          <button type="button" className="pair-device-action" disabled={pairingBusy || !pending.address}
            onClick={() => void openPairing(pendingPeer(pending))}>{t("settings.resumePairing")}</button>
          <button type="button" className="pairing-window-close" disabled={pairingBusy}
            onClick={() => void handleForget(pendingPeer(pending))}>{t("settings.forgetPairing")}</button>
        </div>
      ))}

      <div data-tour="peers" className="device-list" aria-live="polite">
        {demoActive && <div className="device-row peer-device-row demo-device-row">
          <div className="device-avatar">D</div>
          <div className="device-info">
            <div className="device-name"><span className="device-name-text">{DEMO_PEER_HOST}</span><span className={demoPaired ? "peer-badge paired" : "peer-badge unpaired"}>{t(demoPaired ? "settings.paired" : "settings.notPaired")}</span><span className="peer-badge">{demo("demo")}</span></div>
            <div className="device-fingerprint">192.0.2.42:19890 · LAN</div>
            <div className="device-fingerprint">{demo("demoPeerHint")}</div>
          </div>
          <div className="device-actions">
            <button type="button" className="icon-button" onClick={() => setDemoLatency(12)} aria-label={t("settings.testAllConnections")}><Activity size={16} strokeWidth={1.7} aria-hidden="true" /></button>
            {demoLatency !== null && <span className="connection-test-result success">{demoLatency} ms</span>}
            {demoPaired
              ? <label className="toggle" title={demo("demoSyncToggle")}><input type="checkbox" checked={demoSyncEnabled} onChange={event => setDemoSyncEnabled(event.target.checked)} /><div className="toggle-track" /></label>
              : <button type="button" className="pair-device-action" onClick={() => setDemoStage(1)}>{demo("demoPair")}</button>}
          </div>
        </div>}
        {devices && (
          <div className="device-row local-device">
            <div className="device-avatar self">{devices.self.hostname.slice(0, 1).toUpperCase()}</div>
            <div className="device-info">
              <div className="device-name">
                <span className="device-name-text">{devices.self.hostname}</span>
                <span>{t("settings.thisDevice")}</span>
              </div>
              <div className="device-fingerprint">{devices.self.fingerprint}</div>
              {devices.self.iroh_endpoint_id && (
                <div className="device-fingerprint" title={devices.self.iroh_endpoint_id}>
                  iroh: {devices.self.iroh_endpoint_id}
                </div>
              )}
              <div className="peer-route-list local-route-list">
                {(devices.self.routes?.length
                  ? devices.self.routes
                  : devices.self.tailscale_ip
                    ? [{
                      interface: devices.self.connection_mode === "tailscale_only" ? "tailscale" : "lan",
                      address: devices.self.tailscale_ip,
                      status: "connected",
                      online: true,
                      connected: true,
                      latency_ms: null,
                    } satisfies PeerRoute]
                    : []).map((route) => (
                      <div className="peer-route" key={`${route.interface}-${route.address}`}>
                        <span className="peer-route-address">{route.address}</span>
                        <span className={`peer-route-interface ${route.interface}`}>
                          {routeInterfaceLabel(route.interface)}
                        </span>
                        <span className="peer-route-status positive">
                          {t("settings.online")}
                        </span>
                      </div>
                    ))}
              </div>
            </div>
          </div>
        )}

        {devices?.peers.map((peer) => {
          const routes = peer.routes?.length
            ? peer.routes
            : (peer.address || peer.tailscale_ip)
              ? [{
                interface: peer.current_interface ?? (peer.connection_mode === "tailscale" ? "tailscale" : "lan"),
                address: peer.address || peer.tailscale_ip,
                status: peer.current_interface ? "connected" : peer.online ? "online" : "offline",
                online: peer.online,
                connected: Boolean(peer.current_interface),
                latency_ms: null,
                rtt_capable: peer.current_interface !== "iroh",
              } satisfies PeerRoute]
              : [];
          const pairingAddress = pairingAddressForPeer(peer);
          const incompletePairing = pairingStatus?.pending?.find(
            (pending) => pending.hostname === peer.hostname,
          );
          const paired = peer.trusted && !incompletePairing;
          const pairingLabel = incompletePairing
            ? incompletePairing.locally_trusted
              ? "settings.pendingPeerCompletion"
              : "settings.pendingPairing"
            : paired ? "settings.paired" : "settings.notPaired";
          return (
            <div className="device-row peer-device-row" key={peer.hostname}>
              <div className="device-avatar">{peer.hostname.slice(0, 1).toUpperCase()}</div>
              <div className="device-info">
                <div className="device-name">
                  <span className="device-name-text">{peer.hostname}</span>
                  <span className={paired ? "peer-badge paired" : "peer-badge unpaired"}>
                    {t(pairingLabel)}
                  </span>
                </div>
                <div className="device-fingerprint">
                  {peer.trusted ? peer.fingerprint : t("settings.waitingSecurePairing")}
                </div>
                <div className={`peer-sync-state ${peerCanSync(peer) ? "ready" : "blocked"}`}>
                  {peerCanSync(peer)
                    ? t("settings.syncReady")
                    : !peer.trusted
                      ? t("settings.syncNeedsPairing")
                      : !peer.enabled
                        ? t("settings.syncPeerPaused")
                        : t("settings.syncNoRoute")}
                </div>
                {peer.required_protocol_version != null && (
                  <div className="peer-protocol-warning" role="status">
                    {t("settings.protocolUpgradeRequired").replace(
                      "{version}",
                      String(peer.required_protocol_version),
                    )}
                  </div>
                )}
                {routes.length > 0 ? (
                  <div className="peer-route-list">
                    {routes.map((route) => {
                      const testKey = `${peer.hostname}|${route.interface}|${route.address}`;
                      const test = connectionTests[testKey];
                      const reachabilityStatus = route.status === "connected" ? "online" : route.status;
                      return (
                        <div className="peer-route" key={`${route.interface}-${route.address}`}>
                          <span className="peer-route-address" title={route.address}>{route.address}</span>
                          <span className={`peer-route-interface ${route.interface}`}>
                            {routeInterfaceLabel(route.interface)}
                          </span>
                          <span className={`peer-route-status health-${reachabilityStatus}`}>
                            {reachabilityStatus === "online"
                              ? `${t("settings.online")}${route.latency_ms != null ? ` · ${route.latency_ms} ms` : ""}`
                              : reachabilityStatus === "confirming"
                                ? t("settings.confirming")
                                : reachabilityStatus === "discovered"
                                  ? t("settings.discovered")
                                  : t("settings.offline")}
                          </span>
                          <span className={`peer-route-connection ${route.connected ? "connected" : "idle"}`}>
                            {t(route.connected ? "settings.connected" : "settings.notConnected")}
                          </span>
                          <button
                            type="button"
                            className="connection-test-button"
                            disabled={test?.status === "testing" || !routeSupportsLatencyTest(route)}
                            onClick={() => void handleTestConnection(peer, route)}
                            title={!routeSupportsLatencyTest(route)
                              ? t("settings.testRouteRediscover")
                              : t(route.interface === "iroh" ? "settings.testRoute" : "settings.testTcpPort")}
                            aria-label={`${t("settings.testAddress")}: ${route.address}`}
                          >
                            {test?.status === "testing"
                              ? <RefreshCw className="spin" size={16} strokeWidth={1.7} aria-hidden="true" />
                              : <Activity size={16} strokeWidth={1.7} aria-hidden="true" />}
                          </button>
                          {test?.status === "success" && (
                            <span className="connection-test-result success">
                              {test.latency_ms} ms
                              {test.path === "relay" && ` · ${t("settings.relayPath")}`}
                            </span>
                          )}
                          {test?.status === "error" && (
                            <span className="connection-test-result error">
                              {t("settings.failed")}
                            </span>
                          )}
                        </div>
                      );
                    })}
                  </div>
                ) : (
                  <div className="device-address">
                    {t("settings.pairedWaiting")}
                  </div>
                )}
              </div>
              <div className="device-actions">
                {peer.trusted ? (
                  <>
                    <label className="toggle" title={t(peer.enabled ? "settings.disableSync" : "settings.enableSync")}>
                      <input
                        type="checkbox"
                        checked={peer.enabled}
                        onChange={(event) => void handlePeerToggle(peer, event.target.checked)}
                      />
                      <div className="toggle-track" />
                    </label>
                    <button
                      type="button"
                      className="icon-button"
                      onClick={() => void handleForget(peer)}
                      title={t("settings.forgetPairing")}
                      aria-label={t("settings.forgetPairing")}
                    >
                      <Trash2 size={16} strokeWidth={1.7} aria-hidden="true" />
                    </button>
                  </>
                ) : (
                  <button
                    type="button"
                    className="pair-device-action"
                    onClick={() => void openPairing(peer)}
                    disabled={!pairingAddress}
                    title={pairingAddress ? undefined : t("settings.pairUnavailable")}
                  >
                    {t("settings.pair")}
                  </button>
                )}
              </div>
            </div>
          );
        })}

        {devicesLoading && !devices && (
          <div className="device-list-state">{t("settings.discoveringDevices")}</div>
        )}
        {!devicesLoading && devices && devices.peers.length === 0 && (
          <div className="device-list-state">
            {t("settings.noDevices")}
          </div>
        )}
        {!devicesLoading && devicesError && (
          <div className="device-list-state error">
            {t(settings.connection_mode === "tailscale_only"
              ? "settings.tailscaleUnavailable"
              : settings.connection_mode === "iroh_only"
                ? "settings.irohUnavailable"
                : "settings.lanUnavailable")}
          </div>
        )}
      </div>

      {demoStage > 0 && <div className="tour-demo-dialog" role="dialog" aria-modal="true" aria-label={demo("demoPairingTitle")}>
        <div><strong>{demo("demoPairingTitle")}</strong><span>{DEMO_PEER_HOST}</span><b>246 810</b><p>{demoStage === 3 ? demo("demoPaired") : demo("demoCode")}</p>
          {demoStage < 3 ? <button type="button" className="pair-device-action" onClick={() => setDemoStage(value => { if (value === 2) setDemoPaired(true); return value + 1; })}>{demo(demoStage === 1 ? "demoContinue" : "demoConfirm")}</button> : <button type="button" className="pair-device-action" onClick={() => setDemoStage(0)}>{demo("finish")}</button>}
          <button type="button" onClick={() => setDemoStage(0)}>{t("common.close")}</button>
        </div>
      </div>}

      {["auto", "iroh_only"].includes(settings.connection_mode) && (
        <RemotePairingPanel
          t={t}
          invite={remotePairing.invite}
          linkDraft={remotePairing.linkDraft}
          linkPreview={remotePairing.linkPreview}
          busy={remotePairing.remotePairingBusy}
          error={remotePairing.remotePairingError}
          copied={remotePairing.copied}
          defaultExpanded={defaultExpandedRemotePairing}
          onCreateInvite={remotePairing.handleCreateInvite}
          onLinkChange={remotePairing.handleLinkChange}
          onInspectLink={remotePairing.handleInspectLink}
          onStartPairing={remotePairing.handleStartRemotePairing}
          onCancelInvite={remotePairing.handleCancelInvite}
          onCopyInvite={remotePairing.handleCopyInvite}
        />
      )}
    </section>
  );
}

import { act, fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { SettingsConnectionsSectionProps } from "./SettingsSectionTypes";
import type { SettingsData } from "../../types/settings.generated";
import { probePeerAddress, type PairingStatus } from "../../tailsyncClient";
import { saveTour } from "../../onboarding/tourState";
import { StableIpcError } from "../../utils/stableIpcError";
import { SettingsConnectionsSection } from "./SettingsConnectionsSection";

vi.mock("../../tailsyncClient", async (importOriginal) => ({
  ...await importOriginal<typeof import("../../tailsyncClient")>(),
  probePeerAddress: vi.fn(),
}));

const mockDevices = {
  self: {
    hostname: "DESKTOP-TEST",
    fingerprint: "SHA256:abcd1234local",
    connection_mode: "auto",
    routes: [
      {
        interface: "lan",
        address: "192.168.1.100:52520",
        status: "connected",
        online: true,
        connected: true,
        latency_ms: null,
      },
    ],
  },
  peers: [
    {
      hostname: "MACBOOK-PRO",
      fingerprint: "SHA256:ef5678peer",
      trusted: true,
      enabled: true,
      online: true,
      routes: [
        {
          interface: "lan",
          address: "192.168.1.101:52520",
          status: "connected",
          online: true,
          connected: true,
          latency_ms: 12,
        },
      ],
    },
  ],
};

const labels: Record<string, string> = {
  "settings.connectionsTitle": "Connections & devices",
  "settings.connectionsDescription": "Choose how TailSync finds devices and manage secure pairing",
  "settings.refreshDevices": "Refresh devices",
  "settings.connectionMode": "Connection mode",
  "settings.connectionModeDescription": "Choose how TailSync discovers devices and manage secure pairing",
  "settings.modeAuto": "Automatic",
  "settings.modeLan": "Local network",
  "settings.modeIroh": "Iroh",
  "settings.modeTailscale": "Tailscale",
  "settings.devicePairing": "Device pairing",
  "settings.pairingClosed": "Currently closed",
  "settings.allowPairing": "Allow pairing",
  "settings.thisDevice": "This device",
  "settings.remotePairing": "Remote pairing",
  "settings.remotePairingDescription": "Pair devices over the internet via Iroh without port forwarding",
  "settings.createRemoteInvite": "Create invite link",
  "settings.createRemoteInviteDescription": "Create a one-time link on this device",
  "settings.useRemoteInvite": "Use invite link",
  "settings.useRemoteInviteDescription": "Paste the link from the other device",
  "settings.paired": "Paired",
  "settings.online": "Online",
  "settings.syncReady": "Sync ready",
};

function renderConnections(mode: "auto" | "lan_only" | "iroh_only" | "tailscale_only" = "auto", overrides: Partial<SettingsConnectionsSectionProps> = {}) {
  const settings = {
    connection_mode: mode,
  } as SettingsData;

  const remotePairing = {
    invite: null,
    linkDraft: "",
    linkPreview: null,
    remotePairingBusy: false,
    remotePairingError: null,
    copied: false,
    handleCreateInvite: vi.fn(),
    handleLinkChange: vi.fn(),
    handleInspectLink: vi.fn(),
    handleStartRemotePairing: vi.fn(),
    handleCancelInvite: vi.fn(),
    handleCopyInvite: vi.fn(),
  };

  return render(
    <SettingsConnectionsSection
      settings={settings}
      t={(key) => labels[key] ?? key}
      devices={mockDevices as any}
      devicesLoading={false}
      devicesError=""
      pairingStatus={null}
      pairingBusy={false}
      connectionTests={{}}
      refreshDevices={vi.fn()}
      handleConnectionMode={vi.fn()}
      closePairing={vi.fn()}
      handleEnablePairing={vi.fn()}
      handleTestConnection={vi.fn()}
      handlePeerToggle={vi.fn()}
      handleForget={vi.fn()}
      openPairing={vi.fn()}
      remotePairing={remotePairing}
      {...overrides}
    />,
  );
}

describe("SettingsConnectionsSection", () => {
  it("keeps the scoped cancel action available during a pending manual handshake", () => {
    const closePairing = vi.fn();
    renderConnections("auto", { closePairing, manualPairingPending: true, pairingBusy: true });
    expect(screen.getByText("settings.secureHandshake")).toBeInTheDocument();
    const cancel = screen.getByRole("button", { name: "settings.cancel" });
    expect(cancel).toBeEnabled();
    fireEvent.click(cancel);
    expect(closePairing).toHaveBeenCalledTimes(1);
  });
  it("gates manual LAN controls by mode and the guided tour", () => {
    const { unmount } = renderConnections("iroh_only");
    expect(screen.queryByRole("textbox", { name: "settings.manualLanTitle" })).not.toBeInTheDocument();
    unmount();
    renderConnections("lan_only");
    expect(screen.getByRole("button", { name: "settings.probeLanIp" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "settings.pairByIp" })).toBeDisabled();
    try {
      act(() => saveTour({ active: true, index: 0 }));
      expect(screen.queryByRole("textbox", { name: "settings.manualLanTitle" })).not.toBeInTheDocument();
    } finally {
      act(() => saveTour({ active: false, index: 0 }));
    }
  });

  it("shows manual probe and pairing failures inline without exposing type names", async () => {
    vi.mocked(probePeerAddress).mockRejectedValueOnce(new StableIpcError({
      schema_version: 1, code: "not_found", retryable: false,
      message_key: "error.not_found", detail_class: "resource",
    }));
    const openPairing = vi.fn().mockRejectedValue(new Error("Pairing unavailable"));
    renderConnections("auto", { openPairing });
    fireEvent.change(screen.getByRole("textbox", { name: "settings.manualLanTitle" }), { target: { value: " 192.168.1.10 " } });
    fireEvent.click(screen.getByRole("button", { name: "settings.probeLanIp" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("settings.manualLanNotFound");
    expect(probePeerAddress).toHaveBeenCalledWith("192.168.1.10");
    fireEvent.click(screen.getByRole("button", { name: "settings.pairByIp" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(/^Pairing unavailable$/);
    expect(openPairing).toHaveBeenCalledWith(expect.objectContaining({ address: "192.168.1.10" }), true);
  });

  it("renders connection mode caption and device list above remote pairing drawer", () => {
    const { container } = renderConnections("auto");

    // Check connection mode description
    expect(
      screen.getByText("Choose how TailSync discovers devices and manage secure pairing"),
    ).toBeInTheDocument();

    // Check that device-list comes before remote-pairing-panel in the DOM
    const deviceList = container.querySelector(".device-list");
    const remotePairing = container.querySelector(".remote-pairing-panel");
    expect(deviceList).toBeInTheDocument();
    expect(remotePairing).toBeInTheDocument();
    expect(
      deviceList!.compareDocumentPosition(remotePairing!) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });

  it("remote pairing drawer is collapsed by default and expands on click in auto mode", () => {
    renderConnections("auto");

    // Drawer header summary is visible
    expect(screen.getByText("Remote pairing")).toBeInTheDocument();
    expect(
      screen.getByText("Pair devices over the internet via Iroh without port forwarding"),
    ).toBeInTheDocument();

    // The inner create button should NOT be in the document while collapsed
    expect(screen.queryByText("Create a one-time link on this device")).not.toBeInTheDocument();

    // Click to expand drawer
    const drawerHeader = screen.getByRole("button", { name: /Remote pairing/i });
    fireEvent.click(drawerHeader);

    // Inner invite cards are now rendered
    expect(screen.getByText("Create a one-time link on this device")).toBeInTheDocument();
    expect(screen.getByText("Paste the link from the other device")).toBeInTheDocument();
  });

  it("hides the remote pairing drawer in lan_only and tailscale_only modes", () => {
    const { container: lanContainer } = renderConnections("lan_only");
    expect(lanContainer.querySelector(".remote-pairing-panel")).toBeNull();

    const { container: tailscaleContainer } = renderConnections("tailscale_only");
    expect(tailscaleContainer.querySelector(".remote-pairing-panel")).toBeNull();
  });

  it("shows the remote pairing drawer in iroh_only mode", () => {
    const { container } = renderConnections("iroh_only");
    expect(container.querySelector(".remote-pairing-panel")).not.toBeNull();
  });
});


it("exposes pending recovery without presenting a trusted online device", () => {
  const openPairing = vi.fn(); const handleForget = vi.fn();
  renderConnections("auto", { devices: null, openPairing, handleForget,
    pairingStatus: { pairing_enabled: false, phase: "disabled", failed_attempts: 0, max_failures: 5, remaining_seconds: 0,
      pending: [{hostname:"incomplete-device",address:"192.168.1.2",interface:"lan",fingerprint:"pending-fingerprint",locally_trusted:false}] } });
  expect(screen.getByText("settings.pendingPairing")).toBeInTheDocument();
  expect(screen.queryByText("settings.pendingPeerCompletion")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", {name:"settings.resumePairing"}));
  expect(openPairing).toHaveBeenCalledWith(expect.objectContaining({hostname:"incomplete-device",trusted:false,online:false,address:"192.168.1.2"}));
  fireEvent.click(screen.getByRole("button", {name:labels["settings.forgetPairing"] ?? "settings.forgetPairing"}));
  expect(handleForget).toHaveBeenCalledWith(expect.objectContaining({hostname:"incomplete-device",trusted:false}));
});

it("keeps an active trust row pending until the commit exchange completes", () => {
  const status: PairingStatus = {
    pairing_enabled: true, phase: "finalizing", failed_attempts: 0,
    max_failures: 5, remaining_seconds: 30,
    pending: [{ hostname: "MACBOOK-PRO", address: "192.168.1.101",
      interface: "lan", fingerprint: "SHA256:ef5678peer", locally_trusted: true }],
  };
  const { container, unmount } = renderConnections("auto", { pairingStatus: status });
  expect(container.querySelector(".peer-badge")?.textContent).toBe("settings.pendingPeerCompletion");
  expect(screen.queryByText("Paired")).not.toBeInTheDocument();
  // Local admission already exists; the label must not change its sync policy.
  expect(screen.getByText("Sync ready")).toBeInTheDocument();
  unmount();
  const completed = renderConnections("auto", {
    pairingStatus: { ...status, pairing_enabled: false, phase: "paired", pending: [] },
  });
  expect(completed.container.querySelector(".peer-badge")?.textContent).toBe("Paired");
});

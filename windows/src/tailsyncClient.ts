// Typed Tauri command boundary.
//
// The Windows UI reaches the Rust command layer only through this module
// (R008). Feature sections land here incrementally (T241+); JSON command
// names and payload shapes are the wire contract and must not change.

import * as Contract from "./types/localContracts.generated";
import { invoke } from "./diagnostics/localIpcMetrics";
import type { PreviewResponseInput } from "./utils/historyPreview";
import type { SettingsData, SettingsPatch } from "./types/settings.generated";

// ---------------------------------------------------------------------------
// Updater (T241 pilot)
// ---------------------------------------------------------------------------

export interface UpdateStatus {
  current_version: string;
  updates_enabled: boolean;
}

export interface UpdateInfo {
  current_version: string;
  version: string;
  notes?: string | null;
  published_at?: string | null;
}

export function getUpdateStatus(): Promise<UpdateStatus> {
  return invoke<UpdateStatus>("get_update_status");
}

export function checkForUpdate(): Promise<UpdateInfo | null> {
  return invoke<UpdateInfo | null>("check_for_update");
}

export function installUpdate(): Promise<boolean> {
  return invoke<boolean>("install_update");
}

// ---------------------------------------------------------------------------
// Storage (T242)
// ---------------------------------------------------------------------------

export type StorageStatus = Omit<Contract.StorageStatus, "error"> & Partial<Pick<Contract.StorageStatus, "error">>;

export interface StorageMigrationResult {
  new_root: string;
  old_root: string;
  old_size_bytes: number;
}

export function getStorageStatus(): Promise<StorageStatus> {
  return invoke<unknown>("get_storage_status").then(Contract.decodeStorageStatus);
}

export function changeStorageLocation(parent: string): Promise<StorageMigrationResult> {
  return invoke<StorageMigrationResult>("change_storage_location", { parent });
}

export function deleteOldStorage(path: string): Promise<void> {
  return invoke<void>("delete_old_storage", { path });
}

// ---------------------------------------------------------------------------
// Settings — read (shared by both pages; write-side migrates later)
// ---------------------------------------------------------------------------

export function getSettings(): Promise<SettingsData> {
  return invoke<SettingsData>("get_settings");
}

export type LocalCapabilities = Contract.LocalCapabilities;
export const decodeLocalCapabilities = Contract.decodeLocalCapabilities;

export function getLocalCapabilities(): Promise<LocalCapabilities> {
  return invoke<unknown>("get_local_capabilities").then(decodeLocalCapabilities);
}

// ---------------------------------------------------------------------------
// History — read side (T243)
// ---------------------------------------------------------------------------

export type HistoryCategory =
  | "text"
  | "website"
  | "code"
  | "command"
  | "structured_data"
  | "path"
  | "image"
  | "file";

export type HistoryEntry = Pick<Contract.HistoryEntry, "id" | "timestamp" | "type" | "description" | "data_hash" | "size_bytes" | "source_peer"> &
  Partial<Omit<Contract.HistoryEntry, "id" | "timestamp" | "type" | "description" | "data_hash" | "size_bytes" | "source_peer" | "categories">> & { categories?: HistoryCategory[] };

export interface ImageThumbnail {
  id: number;
  thumbnail_b64: string;
  thumbnail_width: number;
  thumbnail_height: number;
  cache_key?: string;
}

export type HistoryPageResult = Omit<Contract.HistoryQueryPage, "entries"> & { entries: HistoryEntry[] };

export type HistoryCollection = "all" | "favorites";
export type PreviewWindowOwner = "history" | "favorites";

export type FavoriteMutation = Contract.FavoriteMutation;

export interface HistoryCapabilities {
  classifier_version: number;
  categories: HistoryCategory[];
  multiple_labels: boolean;
  date_range_filter: boolean;
}

export interface MigrationDiagnostics {
  unresolved_count: number;
}

export type SyncWarning = Contract.SyncWarning;

export type FileProgress = Contract.FileProgress;

export type RuntimeNotification = Contract.RuntimeNotification;

export type RuntimeSnapshot = Contract.WindowsRuntimeSnapshot;

export type HistoryPageQuery = {
  keyword: string | null;
  category: HistoryCategory | null;
  startTime: string | null;
  endTime: string | null;
  limit: number;
  offset: number;
  collection?: HistoryCollection;
};

export function getImageData(id: number, cacheKey?: string): Promise<ImageThumbnail> {
  return invoke<ImageThumbnail>("get_image_data", { id, ...(cacheKey ? { cacheKey } : {}) });
}

/**
 * Load a full history preview through Tauri's raw IPC response path.
 *
 * The returned ArrayBuffer uses the versioned TSPV envelope decoded by
 * `utils/historyPreview.ts`; keeping the payload binary avoids the memory and
 * CPU overhead of base64 for previews up to the shared 64 MiB limit.
 */
export function getPreview(id: number, batchId?: string | null): Promise<PreviewResponseInput> {
  return invoke<PreviewResponseInput>("get_preview", {
    id,
    ...(batchId ? { batchId } : {}),
  });
}

export async function getDocumentPreview(request: import("./types/localContracts.generated").DocumentRequest, signal?: AbortSignal): Promise<import("./utils/documentPreview").DecodedDocumentFrame> {
  const decoder = await import("./utils/documentPreview");
  const cancel = () => { void cancelDocumentPreview(request).catch(() => undefined); };
  if (signal?.aborted) throw new Error("Document request cancelled");
  signal?.addEventListener("abort", cancel, { once: true });
  try {
    const response = await invoke<PreviewResponseInput>("get_document_preview", { request });
    if (signal?.aborted) throw new Error("Document request cancelled");
    const frame = decoder.decodeDocumentFrame(response, request);
    for (const asset of frame.document.assets) {
      if (signal?.aborted || await decoder.documentAssetBytes(frame, asset) === null) throw new Error("Document assets unavailable");
    }
    if (signal?.aborted) throw new Error("Document request cancelled");
    const current = await validateDocumentPreview(request, frame.metadata.stamp);
    if (signal?.aborted) throw new Error("Document request cancelled");
    if (!current) throw new Error("Document request stale");
    return frame;
  } catch (error) { cancel(); throw error; }
  finally { signal?.removeEventListener("abort", cancel); }
}

export function validateDocumentPreview(request: import("./types/localContracts.generated").DocumentRequest, stamp: string): Promise<boolean> {
  return invoke<boolean>("validate_document_preview", { request, stamp });
}

const pendingDocumentCancels = new Map<string, Contract.DocumentRequest>();
let runningDocumentCancel: Contract.DocumentRequest | null = null;
let documentCancelWorker: Promise<void> | null = null;

export function cancelDocumentPreview(request: Contract.DocumentRequest): Promise<void> {
  if (request.owner !== "history" && request.owner !== "favorites") return Promise.resolve();
  const pending = pendingDocumentCancels.get(request.owner);
  if ((!pending || pending.generation < request.generation)
    && (!runningDocumentCancel || runningDocumentCancel.owner !== request.owner || runningDocumentCancel.generation < request.generation)) {
    pendingDocumentCancels.set(request.owner, request);
  }
  if (documentCancelWorker) return documentCancelWorker;
  documentCancelWorker = (async () => {
    while (pendingDocumentCancels.size > 0) {
      const [owner, current] = pendingDocumentCancels.entries().next().value!;
      pendingDocumentCancels.delete(owner);
      runningDocumentCancel = current;
      try { await invoke<void>("cancel_document_preview", { request: current }); }
      catch { }
      finally { runningDocumentCancel = null; }
    }
  })().finally(() => { documentCancelWorker = null; });
  return documentCancelWorker;
}

export interface PreviewWindowRequest {
  entryId: number;
  batchId?: string | null;
}

export interface PreviewWindowSnapshot {
  revision: number;
  entryId: number;
  batchId: string | null;
  owner: PreviewWindowOwner;
  takeFocus: boolean;
  documentEligible?: boolean;
}

export function openPreviewWindow(
  entryId: number,
  batchId?: string | null,
  owner: HistoryCollection = "all",
  takeFocus = true,
): Promise<PreviewWindowSnapshot> {
  return invoke<PreviewWindowSnapshot>("open_preview_window", {
    request: {
      entryId,
      takeFocus,
      batchId: batchId ?? null,
      owner: owner === "favorites" ? "favorites" : "history",
    },
  });
}

export function getPreviewWindowRequest(): Promise<PreviewWindowSnapshot | null> {
  return invoke<PreviewWindowSnapshot | null>("get_preview_window_request");
}

export function closePreviewWindow(owner?: HistoryCollection): Promise<void> {
  return owner
    ? invoke<void>("close_preview_window", {
        owner: owner === "favorites" ? "favorites" : "history",
      })
    : invoke<void>("close_preview_window");
}

export function closeHistoryWindow(): Promise<void> {
  return invoke<void>("close_history_window");
}

export function openHistoryWindow(): Promise<void> {
  return invoke<void>("open_history_window");
}

export function openOnboardingWindow(): Promise<void> {
  return invoke<void>("open_onboarding_window");
}

export function dismissOnboarding(): Promise<void> {
  return invoke<void>("dismiss_onboarding");
}

export function suppressOnboarding(): Promise<void> {
  return invoke<void>("suppress_onboarding");
}

export function onboardingSuppressed(): Promise<boolean> {
  return invoke<boolean>("onboarding_suppressed");
}

export function openFavoritesWindow(): Promise<void> {
  return invoke<void>("open_favorites_window");
}

export function closeFavoritesWindow(): Promise<void> {
  return invoke<void>("close_favorites_window");
}

export function openSettingsWindow(): Promise<void> {
  return invoke<void>("open_settings_window");
}

export function closeSettingsWindow(): Promise<void> {
  return invoke<void>("close_settings_window");
}

export function openConnectionsWindow(): Promise<void> {
  return invoke<void>("open_connections_window");
}

export function closeConnectionsWindow(): Promise<void> {
  return invoke<void>("close_connections_window");
}

export function syncPreviewWindowMinimized(
  minimized: boolean,
  owner: HistoryCollection = "all",
): Promise<void> {
  return invoke<void>("sync_preview_window_minimized", {
    minimized,
    owner: owner === "favorites" ? "favorites" : "history",
  });
}

export function getMigrationDiagnostics(): Promise<MigrationDiagnostics> {
  return invoke<MigrationDiagnostics>("get_migration_diagnostics");
}

export function getHistoryCapabilities(): Promise<HistoryCapabilities> {
  return invoke<HistoryCapabilities>("get_history_capabilities");
}

export async function getHistoryPage(query: HistoryPageQuery, isCurrent: () => boolean = () => true): Promise<HistoryPageResult> {
  for (let batch = 0; batch < 256; batch += 1) {
    if (!isCurrent()) throw new DOMException("History query cancelled", "AbortError");
    const value = await invoke<unknown>("get_history_page", query);
    if (!isCurrent()) throw new DOMException("History query cancelled", "AbortError");
    const result = Contract.decodeHistoryQueryPage(value) as HistoryPageResult;
    if (!result.display_index_pending) return result;
    await new Promise(resolve => window.setTimeout(resolve, 20));
  }
  throw new Error("History display index is still rebuilding; retry to continue");
}

export function getVersion(): Promise<{ version: number }> {
  return invoke<{ version: number }>("get_version");
}

export function waitRuntimeSnapshot(
  sinceRevision: number,
  waitMs = 2_500,
  sinceNotificationId = 0,
): Promise<RuntimeSnapshot> {
  return invoke<unknown>("wait_runtime_snapshot", {
    sinceRevision,
    waitMs,
    sinceNotificationId,
  }).then(value => Contract.decodeWindowsRuntimeSnapshot(value) as RuntimeSnapshot);
}

export function getSyncWarning(): Promise<SyncWarning | null> {
  return invoke<SyncWarning | null>("get_sync_warning");
}

/// Confirm that the warning with this id has been shown. The daemon consumes exactly
/// that warning, so a warning stays readable until a window can actually display it —
/// a hidden tray window can observe it without taking it away — and a newer warning
/// having replaced it returns false rather than silently clearing the new one.
export function ackSyncWarning(id: number): Promise<boolean> {
  return invoke<boolean>("ack_sync_warning", { id });
}

export function getFileProgress(): Promise<FileProgress> {
  return invoke<FileProgress>("get_file_progress");
}

// ---------------------------------------------------------------------------
// History — write side (T244)
// ---------------------------------------------------------------------------

export function restoreEntry(id: number, format?: string, identity?: Contract.HistoryIdentity | null, originalId?: number): Promise<Contract.HistoryRestoreReport | void> {
  const args: Record<string, unknown> = format ? { id, restoreFormat: format } : { id };
  if (identity) { args.restoreIdentity = identity; args.restoreOriginalId = originalId ?? id; }
  return invoke<unknown>("restore_entry", args).then((value) => value == null ? undefined : Contract.decodeHistoryRestoreReport(value));
}

export function deleteEntry(id: number): Promise<void> {
  return invoke<void>("delete_entry", { id });
}
export type ArchiveEntryImagesReport = Contract.ArchiveEntryImagesReport;

export function archiveEntryImages(id: number): Promise<ArchiveEntryImagesReport> {
  return invoke<unknown>("archive_entry_images", { id }).then(Contract.decodeArchiveEntryImagesReport);
}

export type SourceContextGrantReport = Contract.SourceContextGrantReport;
export type SourceContextImportReport = Contract.SourceContextImportReport;
export type SourceContextRevokeReport = Contract.SourceContextRevokeReport;

export function sourceContextGrantCreate(id: number): Promise<SourceContextGrantReport> {
  return invoke<unknown>("source_context_grant_create", { id }).then(Contract.decodeSourceContextGrantReport);
}

export function sourceContextGrantRevoke(grantId: string): Promise<SourceContextRevokeReport> {
  return invoke<unknown>("source_context_grant_revoke", { grantId }).then(Contract.decodeSourceContextRevokeReport);
}

export function sourceContextImport(id: number, path: string): Promise<SourceContextImportReport> {
  return invoke<unknown>("source_context_import", { id, path }).then(Contract.decodeSourceContextImportReport);
}

export function sourceContextExportTicket(path: string, ticket: string): Promise<void> {
  return invoke<void>("source_context_export_ticket", { path, ticket });
}

export function clearHistory(): Promise<void> {
  return invoke<void>("clear_history");
}

export function setHistoryFavorite(id: number, favorite: boolean): Promise<FavoriteMutation> {
  return invoke<unknown>("set_history_favorite", { id, favorite }).then(Contract.decodeFavoriteMutation);
}

export function deleteFavoriteEntry(id: number): Promise<FavoriteMutation> {
  return invoke<FavoriteMutation>("delete_favorite_entry", { id });
}

export function restoreFileBatch(batchId: string): Promise<void> {
  return invoke<void>("restore_file_batch", { batchId });
}

export function setHistoryPinned(id: number, pinned: boolean): Promise<void> {
  return invoke<void>("set_history_pinned", { id, pinned });
}

export function cancelFileBatch(batchId: string): Promise<void> {
  return invoke<void>("cancel_file_batch", { batchId });
}

// ---------------------------------------------------------------------------
// Devices & pairing (T245)
// ---------------------------------------------------------------------------

export type PeerRoute = Pick<Contract.PeerRouteSnapshot, "interface" | "address" | "status" | "online" | "connected"> &
  Partial<Omit<Contract.PeerRouteSnapshot, "interface" | "address" | "status" | "online" | "connected">>;

export type PeerDevice = Pick<Contract.PeerSnapshot, "hostname" | "tailscale_ip" | "address" | "online" | "enabled" | "connection_mode" | "trusted" | "fingerprint"> &
  Partial<Omit<Contract.PeerSnapshot, "hostname" | "tailscale_ip" | "address" | "online" | "enabled" | "connection_mode" | "trusted" | "fingerprint" | "routes">> & { routes?: PeerRoute[] };

export type PeersResponse = Omit<Contract.PeersResponse, "self" | "peers" | "discovery_error"> & {
  self: Omit<Contract.LocalDeviceSnapshot, "iroh_endpoint_id" | "routes"> & Partial<Pick<Contract.LocalDeviceSnapshot, "iroh_endpoint_id">> & { routes?: PeerRoute[] };
  peers: PeerDevice[];
  discovery_error?: string | null;
};

export type PairingPeerStatus = Contract.PairingPeerStatus;

export type PendingPairingSummary = Contract.PendingPairingSummary;
export type PairingStatus = Omit<Contract.PairingStatus, "pending" | "pending_store_unavailable" | "expires_at" | "peer" | "error"> &
  Partial<Pick<Contract.PairingStatus, "pending" | "pending_store_unavailable" | "expires_at" | "peer" | "error">>;

// Pairing status is decoded through the generated contract so an unknown
// `failure_kind` is normalized to `unknown` (and a malformed one is rejected)
// before the UI classifies the failure.
function invokePairingStatus(
  command: string,
  args?: Parameters<typeof invoke>[1],
): Promise<PairingStatus> {
  return invoke<unknown>(command, args).then(value => Contract.decodePairingStatus(value) as PairingStatus);
}

export interface ConnectionTestResult {
  latency_ms: number;
  path?: "tcp" | "direct" | "relay";
}

export function getPeers(): Promise<PeersResponse> {
  return invoke<unknown>("get_peers").then(value => Contract.decodePeersResponse(value) as PeersResponse);
}

export interface ProbePeerResult {
  hostname: string;
  address: string;
  latency_ms?: number | null;
}

export function refreshPeers(): Promise<PeersResponse> {
  return invoke<unknown>("refresh_peers").then(value => Contract.decodePeersResponse(value) as PeersResponse);
}

export function probePeerAddress(address: string): Promise<ProbePeerResult> {
  return invoke<ProbePeerResult>("probe_peer_address", { address });
}

export function togglePeer(hostname: string, enabled: boolean): Promise<void> {
  return invoke<void>("toggle_peer", { hostname, enabled });
}

export function forgetPeer(hostname: string): Promise<void> {
  return invoke<void>("forget_peer", { hostname });
}

export function testConnection(address: string): Promise<ConnectionTestResult> {
  return invoke<ConnectionTestResult>("test_connection", { address });
}

export function enablePairing(): Promise<PairingStatus> {
  return invokePairingStatus("enable_pairing");
}

export function getPairingStatus(): Promise<PairingStatus> {
  return invokePairingStatus("get_pairing_status");
}

export function startPairing(address: string, lanOnly?: boolean, pairingAttemptId?: string): Promise<PairingStatus> {
  return invokePairingStatus("start_pairing", lanOnly ? { address, lanOnly, pairingAttemptId } : { address });
}

export function cancelPairing(pairingAttemptId?: string, pairingSessionId?: number): Promise<PairingStatus> {
  if (pairingSessionId !== undefined) {
    return invokePairingStatus("cancel_pairing", { pairingSessionId });
  }
  return invokePairingStatus("cancel_pairing", pairingAttemptId ? { pairingAttemptId } : undefined);
}

export function confirmPairing(): Promise<PairingStatus> {
  return invokePairingStatus("confirm_pairing");
}

export interface RemotePairingInvite {
  link: string;
  expires_at: number;
  remaining_seconds: number;
}

export interface RemotePairingInvitePreview {
  endpoint_id: string;
  expires_at: number;
  remaining_seconds: number;
}

export type RemoteInviteState = "ready" | "claimed";

export interface RemoteInviteStatus {
  active: boolean;
  state?: RemoteInviteState | null;
  expires_at?: number | null;
  remaining_seconds: number;
}

export function createRemotePairingInvite(): Promise<RemotePairingInvite> {
  return invoke<RemotePairingInvite>("create_remote_pairing_invite");
}

export function inspectRemotePairingLink(link: string): Promise<RemotePairingInvitePreview> {
  return invoke<RemotePairingInvitePreview>("inspect_remote_pairing_link", { link });
}

export function startRemotePairing(link: string): Promise<PairingStatus> {
  return invokePairingStatus("start_remote_pairing", { link });
}

export function getRemotePairingInviteStatus(): Promise<RemoteInviteStatus> {
  return invoke<RemoteInviteStatus>("get_remote_pairing_invite_status");
}

export function cancelRemotePairingInvite(): Promise<PairingStatus> {
  return invokePairingStatus("cancel_remote_pairing_invite");
}

export function takePendingRemotePairingLink(): Promise<string | null> {
  return invoke<string | null>("take_pending_remote_pairing_link");
}

// ---------------------------------------------------------------------------
// Settings — write side (T246)
// ---------------------------------------------------------------------------

/// Send only the fields this window changed and receive the canonical snapshot.
export function updateSettings(patch: SettingsPatch): Promise<SettingsData> {
  return invoke<SettingsData>("update_settings", { settingsJson: JSON.stringify(patch) });
}

export function setSyncEnabled(enabled: boolean): Promise<void> {
  return invoke<void>("set_sync_enabled", { enabled });
}

export function setSyncShortcut(shortcut: string): Promise<void> {
  return invoke<void>("set_sync_shortcut", { shortcut });
}

export function setHistoryShortcut(shortcut: string): Promise<void> {
  return invoke<void>("set_history_shortcut", { shortcut });
}

export function suspendSyncShortcut(): Promise<void> {
  return invoke<void>("suspend_sync_shortcut");
}

export function resumeSyncShortcut(): Promise<void> {
  return invoke<void>("resume_sync_shortcut");
}

// V2 resolved model. Tokens stay structured until this boundary; renderers
// receive no theme-supplied CSS or executable text.
export interface ResolvedThemeV2 {
  id: string;
  digest: string;
  mode: "light" | "dark";
  highContrast: boolean;
  tokens: Record<string, unknown>;
  provenance: Record<string, string>;
  assetSlots: Record<string, { slot: string; key: string; digest: string; mimeType: string; bytes: number; width: number; height: number }>;
}

export function resolveThemeV2(
  themeId: string,
  mode: "light" | "dark",
  highContrast = false,
): Promise<ResolvedThemeV2> {
  return invoke<ResolvedThemeV2>("resolve_theme", { themeId, mode, platform: "windows", highContrast });
}

export interface ThemeDiagnosticV2 { code: string; message: string; jsonPointer: string; severity: "error" | "warning"; platforms: string[]; recoverable: boolean; fallbackApplied: boolean; }

function themeErrorObject(value: unknown): Record<string, unknown> | undefined {
  if (typeof value === "string") {
    try { return themeErrorObject(JSON.parse(value)); } catch { return undefined; }
  }
  if (!value || typeof value !== "object") return undefined;
  return value as Record<string, unknown>;
}

/** Retains the complete Core diagnostic when a Tauri command rejects. */
export function decodeThemeDiagnostic(error: unknown): ThemeDiagnosticV2 | undefined {
  const queue: unknown[] = [error];
  const seen = new Set<object>();
  while (queue.length > 0) {
    const value = queue.shift();
    const object = themeErrorObject(value);
    if (object) {
      if (seen.has(object)) continue;
      seen.add(object);
      if (typeof object.code === "string" && typeof object.message === "string") {
        return {
          code: object.code,
          message: object.message,
          jsonPointer: typeof object.jsonPointer === "string" ? object.jsonPointer : "",
          severity: object.severity === "warning" ? "warning" : "error",
          platforms: Array.isArray(object.platforms)
            ? object.platforms.filter((platform): platform is string => typeof platform === "string")
            : [],
          recoverable: object.recoverable === true,
          fallbackApplied: object.fallbackApplied === true,
        };
      }
      queue.push(object.data, object.error, object.cause, object.message);
    }
  }
  return undefined;
}

export function formatThemeError(error: unknown): string {
  const diagnostic = decodeThemeDiagnostic(error);
  if (diagnostic) {
    const context = [
      diagnostic.jsonPointer,
      diagnostic.platforms.join(", "),
      diagnostic.recoverable ? "recoverable" : "not recoverable",
      diagnostic.fallbackApplied ? "fallback applied" : "fallback not applied",
    ].filter(Boolean).join("; ");
    return `[${diagnostic.severity}] ${diagnostic.code}: ${diagnostic.message}${context ? ` (${context})` : ""}`;
  }
  if (error instanceof Error) return error.message;
  if (typeof error === "string") return error;
  try { return JSON.stringify(error) || "Unknown theme error"; } catch { return "Unknown theme error"; }
}

export interface ThemeV2Descriptor { id: string; storageHandle: string; source: "builtin" | "custom"; version: string; digest: string; name: Record<string, string>; status: "valid" | "invalid"; resolvedLight?: ResolvedThemeV2; resolvedDark?: ResolvedThemeV2; diagnostics: ThemeDiagnosticV2[]; }
export interface LocalThemeSettingsV2 { activeThemeId: string; appearance: "light" | "dark" | "system"; highContrast: boolean; }
export interface UpdateThemeOptions { allowSameVersion?: boolean; allowDowngrade?: boolean; }
export function listThemesV2(): Promise<ThemeV2Descriptor[]> { return invoke<ThemeV2Descriptor[]>("list_themes_v2"); }
export interface ThemeValidationV2 { valid: boolean; digest?: string; candidateVersion?: string; preview?: ResolvedThemeV2; diagnostics: ThemeDiagnosticV2[]; }
export function validateThemeV2(path: string, mode: "light" | "dark" = "light", highContrast = false): Promise<ThemeValidationV2> { return invoke("validate_theme", { path, mode, highContrast }); }
export function installThemeV2(path: string, expectedDigest: string): Promise<ThemeV2Descriptor> { return invoke("install_theme", { path, expectedDigest }); }
export function updateThemeV2(path: string, expectedDigest: string, options: UpdateThemeOptions = {}): Promise<ThemeV2Descriptor> { return invoke("update_theme", { path, expectedDigest, options }); }
export function rollbackThemeV2(themeId: string): Promise<ThemeV2Descriptor> { return invoke("rollback_theme", { themeId }); }
export function deleteThemeV2(themeId: string, storageHandle?: string): Promise<void> { return invoke("delete_theme_v2", { themeId, storageHandle }); }
export function getLocalThemeSettingsV2(): Promise<LocalThemeSettingsV2> { return invoke("get_local_theme_settings"); }
export function setLocalThemeSettingsV2(settings: LocalThemeSettingsV2): Promise<void> { return invoke("set_local_theme_settings", { settings }); }
export function getThemeAssetSlot(themeId: string, digest: string, slot: string): Promise<ArrayBuffer> {
  return invoke<ArrayBuffer>("get_theme_asset_slot", { themeId, digest, slot });
}
export function previewThemeAssetSlot(path: string, digest: string, slot: string): Promise<ArrayBuffer> {
  return invoke<ArrayBuffer>("preview_theme_asset_slot", { path, digest, slot });
}

export function presentPreviewWindow(revision: number): Promise<void> {
  return invoke<void>("get_preview_window_request", { readyRevision: revision });
}

import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Favorites, History } from "./History";
import type { SyncWarning, HistoryEntry } from "../tailsyncClient";
import {
  LONG_PRESS_CHARGE_MS,
  LONG_PRESS_GRACE_MS,
} from "../hooks/useLongPressFavorite";

const {
  invokeMock,
  stopListening,
  onCloseRequestedMock,
  isAlwaysOnTopMock,
  setAlwaysOnTopMock,
  saveMock,
  openMock,
} = vi.hoisted(() => ({
  invokeMock: vi.fn(),
  stopListening: vi.fn(),
  onCloseRequestedMock: vi.fn(),
  isAlwaysOnTopMock: vi.fn(),
  setAlwaysOnTopMock: vi.fn(),
  saveMock: vi.fn(),
  openMock: vi.fn(),
}));

const historyListeners = new Map<string, (event: { payload: unknown }) => void>();
vi.mock("@tauri-apps/api/event", () => ({
  listen: vi.fn((name: string, handler: (event: { payload: unknown }) => void) => {
    historyListeners.set(name, handler);
    return Promise.resolve(() => { historyListeners.delete(name); });
  }),
}));
vi.mock("@tauri-apps/api/core", () => ({ invoke: invokeMock }));
vi.mock("@tauri-apps/plugin-dialog", () => ({ open: openMock, save: saveMock }));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    isMinimized: vi.fn(() => Promise.resolve(false)),
    isAlwaysOnTop: isAlwaysOnTopMock,
    setAlwaysOnTop: setAlwaysOnTopMock,
    onResized: vi.fn(() => Promise.resolve(stopListening)),
    onFocusChanged: vi.fn(() => Promise.resolve(stopListening)),
    onCloseRequested: onCloseRequestedMock,
  }),
}));
vi.mock("../hooks/useTheme", () => ({
  useTheme: () => ({ theme: "light", colorTheme: "tailsync", resolvedColorTheme: "tailsync" }),
}));
vi.mock("../hooks/useI18n", () => ({
  useI18n: () => ({ locale: "en", t: (key: string) => key === "history.syncExpired" ? key + ":{peer}"
    : key === "history.restore.availableContent" ? "Copied saved content; {count} images not saved" : key }),
}));

const entry: HistoryEntry = {
  id: 7,
  timestamp: "2026-08-02T12:00:00Z",
  type: "text",
  description: "Regression entry",
  data_hash: "hash",
  size_bytes: 16,
  source_peer: "Mac",
  category: "text",
  categories: ["text"],
  category_confidence: 100,
  classifier_version: 1,
  pinned: false,
  batch_id: null,
  batch_index: null,
  batch_total: null,
  batch_count: null,
  batch_status: "complete",
};
let defaultEntryPinned = false;

function defaultInvoke(command: string) {
  if (command === "wait_runtime_snapshot") {
    return new Promise(() => undefined);
  }
  if (command === "set_history_favorite") {
    return Promise.resolve({
      affected_ids: [entry.id],
      favorite: !defaultEntryPinned,
    });
  }
  return Promise.resolve(undefined);
}

function completeLongPress(row: HTMLElement, pointerId: number) {
  fireEvent.pointerDown(row, {
    button: 0,
    pointerId,
    clientX: 20,
    clientY: 20,
  });
  act(() => {
    vi.advanceTimersByTime(LONG_PRESS_GRACE_MS + LONG_PRESS_CHARGE_MS);
  });
  fireEvent.pointerUp(row, { pointerId });
}

function openRowActions() {
  const toggle = screen.getByRole("button", { name: "history.composite.moreActions" });
  if (toggle.getAttribute("aria-expanded") !== "true") fireEvent.click(toggle);
}

describe("History item actions", () => {
  afterEach(() => vi.useRealTimers());

  beforeEach(() => {
    localStorage.clear();
    historyListeners.clear();
    defaultEntryPinned = false;
    isAlwaysOnTopMock.mockResolvedValue(false);
    setAlwaysOnTopMock.mockResolvedValue(undefined);
    onCloseRequestedMock.mockImplementation(() => Promise.resolve(stopListening));
    invokeMock.mockImplementation((command: string) => {
      switch (command) {
        case "get_settings":
          return Promise.resolve({ progress_bar_enabled: true });
        case "get_history_page":
          return Promise.resolve({
            entries: [{ ...entry, pinned: defaultEntryPinned }],
            total: 1,
            has_more: false,
          });
        case "get_history_capabilities":
          return Promise.resolve({
            classifier_version: 1,
            categories: ["text", "image", "file"],
            multiple_labels: true,
            date_range_filter: true,
          });
        case "get_migration_diagnostics":
          return Promise.resolve({ unresolved_count: 0 });
        case "get_version":
          return Promise.resolve({ version: 0 });
        case "get_file_progress":
          return Promise.resolve({ active: false, name: "", sent: 0, total: 0 });
        default:
          return defaultInvoke(command);
      }
    });
  });

  it("keeps readonly detail keyboard interaction out of whole-row restore and preview", async () => {
    const detailed = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 0, formats: ["text"],
      restorable_formats: ["text"], withheld_formats: [],
      representation_count: 1, image_count: 0, completeness: "complete",
    } };
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: [detailed], total: 1, has_more: false }) : original(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    const toggle = screen.getByRole("button", { name: "history.composite.details" });
    fireEvent.click(toggle);
    const panel = document.querySelector<HTMLElement>(".item-diagnostics")!;
    panel.focus();
    fireEvent.keyDown(panel, { key: "Enter" });
    fireEvent.keyDown(panel, { key: " ", code: "Space" });
    expect(invokeMock.mock.calls.some(([command]) => command === "restore_entry")).toBe(false);
    expect(invokeMock.mock.calls.some(([command]) => command === "open_preview_window")).toBe(false);
    fireEvent.keyDown(panel, { key: "Escape" });
    expect(document.querySelector(".item-diagnostics")).toBeNull();
    expect(document.activeElement).toBe(toggle);
  });

  it("toggles the history window's always-on-top state and persists it", async () => {
    render(<History />);

    await screen.findByText(entry.description);
    const pin = screen.getByRole("button", { name: "history.pinWindow" });
    await waitFor(() => expect(pin).toBeEnabled());
    expect(pin).toHaveAttribute("aria-pressed", "false");

    fireEvent.click(pin);
    await waitFor(() => {
      expect(setAlwaysOnTopMock).toHaveBeenCalledWith(true);
      expect(pin).toHaveAttribute("aria-pressed", "true");
    });
    expect(localStorage.getItem("tailsync-history-always-on-top")).toBe("true");

    fireEvent.click(pin);
    await waitFor(() => {
      expect(setAlwaysOnTopMock).toHaveBeenLastCalledWith(false);
      expect(pin).toHaveAttribute("aria-pressed", "false");
    });
    expect(localStorage.getItem("tailsync-history-always-on-top")).toBe("false");
  });

  it("shows a retryable notice when history loading fails", async () => {
    let attempts = 0;
    invokeMock.mockImplementation((command: string) => {
      switch (command) {
        case "get_settings":
          return Promise.resolve({ progress_bar_enabled: true });
        case "get_history_page":
          attempts += 1;
          return attempts <= 2
            ? Promise.reject(new Error("database unavailable"))
            : Promise.resolve({
              entries: [{ ...entry, pinned: false }],
              total: 1,
              has_more: false,
            });
        case "get_history_capabilities":
          return Promise.resolve({
            classifier_version: 1,
            categories: ["text", "image", "file"],
            multiple_labels: true,
            date_range_filter: true,
          });
        case "get_migration_diagnostics":
          return Promise.resolve({ unresolved_count: 0 });
        default:
          return defaultInvoke(command);
      }
    });
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => undefined);

    render(<History />);

    await waitFor(() => {
      expect(screen.getByText("history.loadError")).toBeInTheDocument();
      expect(screen.getByRole("button", { name: "history.retry" })).toBeInTheDocument();
    });
    fireEvent.click(screen.getByRole("button", { name: "history.retry" }));
    await screen.findByText(entry.description);
    expect(screen.queryByText("history.loadError")).toBeNull();
    expect(attempts).toBe(3);
    consoleError.mockRestore();
  });

  it("restores the persisted always-on-top state when the window mounts", async () => {
    localStorage.setItem("tailsync-history-always-on-top", "true");

    render(<History />);

    await screen.findByText(entry.description);
    await waitFor(() => {
      expect(setAlwaysOnTopMock).toHaveBeenCalledWith(true);
      expect(screen.getByRole("button", { name: "history.unpinWindow" })).toHaveAttribute(
        "aria-pressed",
        "true",
      );
    });
  });

  it("keeps the window unpinned when restoring the persisted state fails", async () => {
    localStorage.setItem("tailsync-history-always-on-top", "true");
    setAlwaysOnTopMock.mockRejectedValueOnce(new Error("native failure"));

    render(<History />);

    await screen.findByText(entry.description);
    const pin = await screen.findByRole("button", { name: "history.pinWindow" });
    await waitFor(() => expect(pin).toBeEnabled());
    expect(pin).toHaveAttribute("aria-pressed", "false");
  });

  it("keeps a composite item in one row and restores whole content or an explicit format", async () => {
    // R5-04: `png` is present but withheld, because this item carries two images and
    // no standalone PNG — the server refuses an explicit PNG restore for it.
    const rich = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 1, formats: ["text", "html", "png"],
      restorable_formats: ["text", "html"],
      withheld_formats: [{ format: "png", code: "no_single_image" }],
      representation_count: 3, image_count: 2, completeness: "external_references",
    } };
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: [rich], total: 1, has_more: false }) : original(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    expect(document.querySelectorAll(".history-item")).toHaveLength(1);
    expect(screen.getByText(/history.composite.resourcesMissing/)).toBeInTheDocument();
    expect(screen.queryByText(/history\.composite\.formats/)).toBeNull();
    openRowActions();
    expect(
      screen.queryByRole("button", { name: "history.composite.copy.text" })
    ).toBeInTheDocument();
    expect(
      screen.queryByRole("button", { name: "history.composite.copy.png" })
    ).toBeNull();
    expect(
      screen.getByRole("button", { name: "history.composite.archiveImages" })
    ).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "history.composite.authorizeSource" })).toBeNull();
    openRowActions();
    fireEvent.click(screen.getByRole("button", { name: "history.composite.advanced" }));
    expect(
      screen.getByRole("button", { name: "history.composite.authorizeSource" })
    ).toBeInTheDocument();
    expect(
      screen.getByRole("button", { name: "history.composite.importSourcePacket" })
    ).toBeInTheDocument();
    fireEvent.doubleClick(document.querySelector(".history-item")!);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("restore_entry", { id: entry.id }));
  });

  it("restores a server-accepted image format without offering the text entry", async () => {
    const rich = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 1, formats: ["png"],
      restorable_formats: ["png"], withheld_formats: [],
      representation_count: 1, image_count: 1, completeness: "complete",
    } };
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: [rich], total: 1, has_more: false }) : original(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    expect(screen.queryByRole("button", { name: "history.composite.copy.text" })).toBeNull();
    openRowActions();
    fireEvent.click(screen.getByRole("button", { name: "history.composite.copy.png" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("restore_entry", { id: entry.id, restoreFormat: "png" }));
  });

  it("offers no conversion entry for a text-only composite item", async () => {
    const rich = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 1, formats: ["text"],
      restorable_formats: ["text"], withheld_formats: [],
      representation_count: 1, image_count: 0, completeness: "complete",
    } };
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: [rich], total: 1, has_more: false }) : original(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    expect(screen.queryByRole("button", { name: "history.composite.copy.text" })).toBeNull();
    expect(screen.queryByRole("button", { name: "history.composite.copy.png" })).toBeNull();
    expect(screen.queryByRole("button", { name: "history.composite.archiveImages" })).toBeNull();
    expect(
      screen.getByRole("button", { name: "history.composite.details" })
    ).toBeInTheDocument();
    fireEvent.doubleClick(document.querySelector(".history-item")!);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("restore_entry", { id: entry.id }));
  });

  it("opens read-only diagnostics without restoring, deleting or favoring the entry", async () => {
    const rich = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 1, formats: ["text", "html", "png"],
      restorable_formats: ["text", "html"],
      withheld_formats: [{ format: "png", code: "no_single_image" }],
      representation_count: 3, image_count: 2, completeness: "external_references",
    } };
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: [rich], total: 1, has_more: false }) : original(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    const details = screen.getByRole("button", { name: "history.composite.details" });
    expect(details).toHaveAttribute("aria-expanded", "false");
    invokeMock.mockClear();
    fireEvent.click(details);
    expect(
      screen.getByRole("button", { name: "history.composite.details" })
    ).toHaveAttribute("aria-expanded", "true");
    expect(screen.getByText("history.composite.diag.formats")).toBeInTheDocument();
    expect(screen.getByText("text, html, png")).toBeInTheDocument();
    expect(screen.getByText("history.composite.diag.completeness")).toBeInTheDocument();
    expect(screen.getByText("history.composite.diag.withheld")).toBeInTheDocument();
    expect(screen.getByText("png: history.composite.diag.unavailable")).toBeInTheDocument();
    expect(invokeMock).not.toHaveBeenCalledWith("restore_entry", expect.anything());
    expect(invokeMock).not.toHaveBeenCalledWith("delete_entry", expect.anything());
    expect(invokeMock).not.toHaveBeenCalledWith("set_history_favorite", expect.anything());
  });

  it("keeps the native-only risk label and withholds its conversions", async () => {
    const rich = { ...entry, type: "composite", composite: {
      native_only: true, native_item_count: 1, formats: ["text", "png"],
      restorable_formats: [],
      withheld_formats: [{ format: "text", code: "native_only" }, { format: "png", code: "native_only" }],
      representation_count: 2, image_count: 1, completeness: "complete",
    } };
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: [rich], total: 1, has_more: false }) : original(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    expect(screen.getByText(/history.composite.localOnly/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "history.composite.copy.png" })).toBeNull();
    expect(screen.queryByRole("button", { name: "history.composite.copy.text" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "history.composite.details" }));
    expect(screen.getByText("history.composite.diag.nativeOnly")).toBeInTheDocument();
    expect(screen.getByText("history.composite.diag.yes")).toBeInTheDocument();
  });

  it("archives images only on an explicit action and reports which image failed", async () => {
    const rich = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 1, formats: ["html"], restorable_formats: [],
      withheld_formats: [{ format: "html", code: "resources_incomplete" }],
      representation_count: 1, image_count: 0, completeness: "external_references",
    } };
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => {
      if (command === "get_history_page") return Promise.resolve({ entries: [rich], total: 1, has_more: false });
      if (command === "archive_entry_images") return Promise.resolve({ archived: 1, deduplicated: 0, complete: false, failures: [{ image_index: 1, code: "archive_decode" }] });
      return original(command, args);
    });
    render(<History />);
    await screen.findByText(entry.description);
    expect(invokeMock.mock.calls.some(([command]) => command === "archive_entry_images")).toBe(false);
    openRowActions();
    fireEvent.click(screen.getByRole("button", { name: "history.composite.archiveImages" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("archive_entry_images", { id: entry.id }));
    expect(await screen.findByText(/#2: history.composite.archiveInvalid/)).toBeInTheDocument();
    expect(screen.queryByText("history.composite.archiveDone")).toBeNull();
    expect(invokeMock.mock.calls.some(([command]) => command === "restore_entry")).toBe(false);
  });

  it("discards archive feedback after the history session closes and reopens", async () => {
    const rich = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 1, formats: ["html"], restorable_formats: [],
      withheld_formats: [{ format: "html", code: "resources_incomplete" }],
      representation_count: 1, image_count: 0, completeness: "external_references",
    } };
    const original = invokeMock.getMockImplementation()!;
    let finish!: (value: unknown) => void;
    invokeMock.mockImplementation((command: string, args: unknown) => {
      if (command === "get_history_page") return Promise.resolve({ entries: [rich], total: 1, has_more: false });
      if (command === "archive_entry_images") return new Promise(resolve => { finish = resolve; });
      return original(command, args);
    });
    render(<History />);
    await screen.findByText(entry.description);
    openRowActions();
    fireEvent.click(screen.getByRole("button", { name: "history.composite.archiveImages" }));
    await waitFor(() => expect(finish).toBeTypeOf("function"));
    await act(async () => onCloseRequestedMock.mock.calls[0][0]({ preventDefault: vi.fn() }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("close_history_window"));
    await act(async () => historyListeners.get("tailsync://history-open")?.({ payload: {} }));
    const pagesBefore = invokeMock.mock.calls.filter(([command]) => command === "get_history_page").length;
    await act(async () => finish({ archived: 1, deduplicated: 0, complete: true, failures: [] }));
    expect(screen.queryByText("history.composite.archiveDone")).toBeNull();
    expect(invokeMock.mock.calls.filter(([command]) => command === "get_history_page")).toHaveLength(pagesBefore);
  });

  it("authorizes a browser source only on an explicit action and saves the ticket", async () => {
    const rich = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 1, formats: ["html"], restorable_formats: [],
      withheld_formats: [{ format: "html", code: "resources_incomplete" }],
      representation_count: 1, image_count: 0, completeness: "external_references",
    } };
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => {
      if (command === "get_history_page") return Promise.resolve({ entries: [rich], total: 1, has_more: false });
      if (command === "source_context_grant_create") return Promise.resolve({
        grant_id: "ab".repeat(32), origin: "https://example.com", expires_at: 1_760_000_000,
        node_count: 1, budget_bytes: 16, ticket: "{\"kind\":\"tailsync-source-ticket\"}",
      });
      if (command === "source_context_export_ticket") return Promise.resolve(undefined);
      return original(command, args);
    });
    saveMock.mockResolvedValue("/tmp/ticket.json");
    render(<History />);
    await screen.findByText(entry.description);
    expect(invokeMock.mock.calls.some(([command]) => command === "source_context_grant_create")).toBe(false);
    openRowActions();
    fireEvent.click(screen.getByRole("button", { name: "history.composite.advanced" }));
    fireEvent.click(screen.getByRole("button", { name: "history.composite.authorizeSource" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("source_context_grant_create", { id: entry.id }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("source_context_export_ticket", {
      path: "/tmp/ticket.json", ticket: "{\"kind\":\"tailsync-source-ticket\"}",
    }));
    expect(await screen.findByText("history.composite.sourceAuthorized")).toBeInTheDocument();
    expect(await screen.findByRole("button", { name: "history.composite.revokeSource" })).toBeInTheDocument();
  });

  it.each(["save", "open"])("ignores a %s source dialog from a closed history session", async (dialog) => {
    const rich = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 1, formats: ["html"], restorable_formats: [],
      withheld_formats: [{ format: "html", code: "resources_incomplete" }],
      representation_count: 1, image_count: 0, completeness: "external_references",
    } };
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: [rich], total: 1, has_more: false }) : original(command, args));
    let finish!: (path: string) => void;
    const pending = new Promise<string>(resolve => { finish = resolve; });
    (dialog === "save" ? saveMock : openMock).mockReturnValue(pending);
    render(<History />);
    await screen.findByText(entry.description);
    openRowActions();
    fireEvent.click(screen.getByRole("button", { name: "history.composite.advanced" }));
    fireEvent.click(screen.getByRole("button", { name: dialog === "save" ? "history.composite.authorizeSource" : "history.composite.importSourcePacket" }));
    await act(async () => onCloseRequestedMock.mock.calls[0][0]({ preventDefault: vi.fn() }));
    await act(async () => historyListeners.get("tailsync://history-open")?.({ payload: {} }));
    await act(async () => finish("/tmp/stale.json"));
    expect(invokeMock.mock.calls.some(([command]) => command === "source_context_grant_create" || command === "source_context_import")).toBe(false);
  });

  it("revokes a late-created grant instead of exporting it into a new session", async () => {
    const rich = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 1, formats: ["html"], restorable_formats: [],
      withheld_formats: [{ format: "html", code: "resources_incomplete" }],
      representation_count: 1, image_count: 0, completeness: "external_references",
    } };
    const original = invokeMock.getMockImplementation()!;
    let finish!: (value: unknown) => void;
    invokeMock.mockImplementation((command: string, args: unknown) => {
      if (command === "get_history_page") return Promise.resolve({ entries: [rich], total: 1, has_more: false });
      if (command === "source_context_grant_create") return new Promise(resolve => { finish = resolve; });
      if (command === "source_context_grant_revoke") return Promise.resolve({ revoked: true });
      return original(command, args);
    });
    saveMock.mockResolvedValue("/tmp/ticket.json");
    render(<History />);
    await screen.findByText(entry.description);
    openRowActions();
    fireEvent.click(screen.getByRole("button", { name: "history.composite.advanced" }));
    fireEvent.click(screen.getByRole("button", { name: "history.composite.authorizeSource" }));
    await waitFor(() => expect(finish).toBeTypeOf("function"));
    await act(async () => onCloseRequestedMock.mock.calls[0][0]({ preventDefault: vi.fn() }));
    await act(async () => historyListeners.get("tailsync://history-open")?.({ payload: {} }));
    await act(async () => finish({ grant_id: "ab".repeat(32), origin: "https://example.com", expires_at: 1_760_000_000, node_count: 1, budget_bytes: 1024, ticket: "{}" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("source_context_grant_revoke", { grantId: "ab".repeat(32) }));
    expect(invokeMock.mock.calls.some(([command]) => command === "source_context_export_ticket")).toBe(false);
    expect(screen.queryByText("history.composite.sourceAuthorized")).toBeNull();
  });

  it("imports a source packet from a chosen file and reports partial results", async () => {
    const rich = { ...entry, type: "composite", composite: {
      native_only: false, native_item_count: 1, formats: ["html"], restorable_formats: [],
      withheld_formats: [{ format: "html", code: "resources_incomplete" }],
      representation_count: 1, image_count: 0, completeness: "external_references",
    } };
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => {
      if (command === "get_history_page") return Promise.resolve({ entries: [rich], total: 1, has_more: false });
      if (command === "source_context_import") return Promise.resolve({
        imported: 1, deduplicated: 0, complete: false,
        failures: [{ image_index: 1, code: "source_node_missing" }],
      });
      return original(command, args);
    });
    openMock.mockResolvedValue("/tmp/packet.json");
    render(<History />);
    await screen.findByText(entry.description);
    openRowActions();
    fireEvent.click(screen.getByRole("button", { name: "history.composite.advanced" }));
    fireEvent.click(screen.getByRole("button", { name: "history.composite.importSourcePacket" }));
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("source_context_import", { id: entry.id, path: "/tmp/packet.json" }));
    expect(await screen.findByText("history.composite.sourcePartial")).toBeInTheDocument();
  });
  it("keeps row actions gesture-only without rendering action buttons", async () => {
    render(<History />);

    await screen.findByText(entry.description);
    const item = document.querySelector<HTMLElement>(".history-item");
    expect(item).not.toBeNull();
    expect(document.querySelector(".item-actions")).toBeNull();
    expect(screen.queryByRole("button", { name: /history\.restoreEntry/ })).toBeNull();
    expect(screen.queryByRole("button", { name: /history\.deleteEntry/ })).toBeNull();
    expect(item?.querySelector(".pin-entry")).toBeNull();
    expect(screen.queryByRole("button", { name: "history.pin" })).toBeNull();

    invokeMock.mockClear();
    fireEvent.doubleClick(item!);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("restore_entry", { id: entry.id });
    });

    invokeMock.mockClear();
    fireEvent.contextMenu(item!);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("delete_entry", { id: entry.id });
    });
  });

  it("renders restore feedback in the footer instead of above the history list", async () => {
    render(<History />);

    const row = (await screen.findByText(entry.description))
      .closest<HTMLElement>(".history-item");
    expect(row).not.toBeNull();
    fireEvent.doubleClick(row!);

    const notice = await screen.findByRole("status");
    const pagination = document.querySelector(".pagination");
    const historyList = document.querySelector(".history-list");
    expect(pagination).not.toBeNull();
    expect(historyList).not.toBeNull();
    expect(notice.previousElementSibling).toBe(pagination);
    expect(historyList!.compareDocumentPosition(notice) & Node.DOCUMENT_POSITION_FOLLOWING)
      .not.toBe(0);
  });

  it("localises an unknown restore outcome and retries only after an explicit click", async () => {
    const original = invokeMock.getMockImplementation()!;
    let attempts = 0;
    invokeMock.mockImplementation((command: string, args: unknown) => {
      if (command === "restore_entry" && ++attempts === 1) return Promise.reject({
        schema_version: 1, code: "publish_unknown", retryable: true,
        message_key: "history.restore.code.publish_unknown", detail_class: "internal",
      });
      return original(command, args);
    });
    render(<History />);
    const row = (await screen.findByText(entry.description)).closest<HTMLElement>(".history-item")!;
    fireEvent.doubleClick(row);
    await screen.findByText("history.restore.code.publish_unknown");
    expect(screen.queryByText("history.restored")).toBeNull();
    expect(attempts).toBe(1);
    fireEvent.click(screen.getByRole("button", { name: "history.restore.recopy" }));
    await screen.findByText("history.restored");
    expect(attempts).toBe(2);
  });

  it("reports saved-content copying without claiming the missing images were copied", async () => {
    const original = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "restore_entry"
      ? Promise.resolve({ complete: false, missing_images: 2 }) : original(command, args));
    render(<History />);
    const row = (await screen.findByText(entry.description)).closest<HTMLElement>(".history-item")!;
    fireEvent.doubleClick(row);
    await screen.findByText("Copied saved content; 2 images not saved");
    expect(screen.queryByText("history.restored")).toBeNull();
    expect(screen.queryByRole("button", { name: "history.restore.recopy" })).toBeNull();
    expect(invokeMock.mock.calls.filter(([command]) => command === "restore_entry")).toHaveLength(1);
    expect(invokeMock).not.toHaveBeenCalledWith("close_history_window");
  });

  async function prepareUnknownRestore(initialEntry: HistoryEntry = entry as HistoryEntry) {
    const original = invokeMock.getMockImplementation()!;
    let rows: HistoryEntry[] = [{ ...initialEntry }];
    let release: ((value: unknown) => void) | undefined;
    let revision = 0;
    const attemptedIds: number[] = [];
    invokeMock.mockImplementation((command: string, args: unknown) => {
      if (command === "get_history_page") return Promise.resolve({ entries: rows, total: rows.length, has_more: false });
      if (command === "wait_runtime_snapshot") return new Promise(resolve => { release = resolve; });
      if (command === "restore_entry") {
        attemptedIds.push((args as { id: number }).id);
        if (attemptedIds.length === 1) return Promise.reject({
          schema_version: 1, code: "publish_unknown", retryable: true,
          message_key: "history.restore.code.publish_unknown", detail_class: "resource",
        });
      }
      return original(command, args);
    });
    render(<History />);
    const row = (await screen.findByText(entry.description)).closest<HTMLElement>(".history-item")!;
    fireEvent.doubleClick(row);
    await screen.findByText("history.restore.code.publish_unknown");
    return {
      attemptedIds,
      replace: async (nextRows: typeof rows, syncWarning: SyncWarning | null = null) => {
        rows = nextRows;
        await waitFor(() => expect(release).toBeDefined());
        const send = release!; release = undefined;
        await act(async () => {
          send({ revision: ++revision, history_version: revision, progress: null, notifications: [], sync_warning: syncWarning });
          await Promise.resolve();
        });
        await waitFor(() => expect(screen.queryByText(entry.description)).toBeNull());
      },
    };
  }

  function identifiedEntry(id: number, capture: string, content = "hcp1:complete", key: string | null = "hpd1:closed"): HistoryEntry {
    return { ...entry, id, type: "composite", composite: {
      native_only: false, native_item_count: 0, formats: ["text"], restorable_formats: ["text"], withheld_formats: [],
      representation_count: 1, image_count: 0, completeness: "complete", identity: {
        version: 1, capture_id: capture, content_id: content, dedupe_key: key, archive_revision: 1, archive_digest: "archive",
      },
    }} as HistoryEntry;
  }
  it("rebinds a closed content identity and sends the held identity to the daemon", async () => {
    const original = identifiedEntry(entry.id, "first");
    const recovery = await prepareUnknownRestore(original);
    await recovery.replace([{ ...identifiedEntry(8, "second"), description: "Safe replacement" }]);
    fireEvent.click(screen.getByRole("button", { name: "history.restore.recopy" }));
    await screen.findByText("history.restored");
    expect(recovery.attemptedIds).toEqual([entry.id, 8]);
    expect(invokeMock).toHaveBeenCalledWith("restore_entry", { id: 8, restoreOriginalId: entry.id, restoreIdentity: original.composite!.identity });
  });
  it("refuses distinct originals sharing the portable hash", async () => {
    const recovery = await prepareUnknownRestore(identifiedEntry(entry.id, "first", "hcl1:1:a", null));
    await recovery.replace([{ ...identifiedEntry(8, "second", "hcl1:1:b", null), description: "Different original" }]);
    fireEvent.click(screen.getByRole("button", { name: "history.restore.recopy" }));
    await screen.findByText("error.not_found");
    expect(recovery.attemptedIds).toEqual([entry.id]);
  });

  it("refuses legacy recovery across rows even when the portable hash matches", async () => {
    const recovery = await prepareUnknownRestore();
    await recovery.replace([{ ...entry, id: 8, description: "Replacement with identical complete content" }]);
    await screen.findByText("Replacement with identical complete content");
    fireEvent.click(screen.getByRole("button", { name: "history.restore.recopy" }));
    await screen.findByText("error.not_found");
    expect(recovery.attemptedIds).toEqual([entry.id]);
  });

  it("refuses recovery when the saved content was deleted", async () => {
    const recovery = await prepareUnknownRestore();
    await recovery.replace([]);
    fireEvent.click(screen.getByRole("button", { name: "history.restore.recopy" }));
    await screen.findByText("error.not_found");
    expect(recovery.attemptedIds).toEqual([entry.id]);
  });

  it("does not guess a replacement from matching descriptions with different content", async () => {
    const recovery = await prepareUnknownRestore();
    await recovery.replace([{ ...entry, id: 8, description: "Replacement has different content", data_hash: "different" }]);
    fireEvent.click(screen.getByRole("button", { name: "history.restore.recopy" }));
    await screen.findByText("error.not_found");
    expect(recovery.attemptedIds).toEqual([entry.id]);
  });

  it("keeps deliberate Unknown recovery visible after the ordinary notice expires", async () => {
    const recovery = await prepareUnknownRestore();
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 6100)); });
    expect(screen.getByRole("button", { name: "history.restore.recopy" })).toBeInTheDocument();
    expect(screen.getByText("history.restore.code.publish_unknown")).toBeInTheDocument();
    expect(recovery.attemptedIds).toEqual([entry.id]);
  }, 10_000);

  it("does not acknowledge a warning hidden behind deliberate restore recovery", async () => {
    const recovery = await prepareUnknownRestore();
    await recovery.replace([{ ...entry, id: 8, description: "Same content after capture" }], {
      id: 91, kind: "expired_event", peer: "test-peer", occurred_at_ms: 1,
    });
    expect(screen.getByText("history.restore.code.publish_unknown")).toBeInTheDocument();
    expect(screen.queryByText("history.syncExpired:test-peer")).toBeNull();
    expect(invokeMock).not.toHaveBeenCalledWith("ack_sync_warning", { id: 91 });
    fireEvent.click(screen.getByRole("button", { name: "history.dismissNotice" }));
    await screen.findByText("history.syncExpired:test-peer");
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("ack_sync_warning", { id: 91 }));
    expect(recovery.attemptedIds).toEqual([entry.id]);
  });

  it("uses one footer stamp for favorite state and long-press feedback", async () => {
    render(<History />);

    const row = (await screen.findByText(entry.description))
      .closest<HTMLElement>(".history-item");
    expect(row).not.toBeNull();
    expect(screen.queryByRole("button", { name: "history.pin" })).toBeNull();
    expect(row?.querySelectorAll(".favorite-stamp")).toHaveLength(1);
    const footer = row!.querySelector<HTMLElement>(".item-footer");
    const stamp = row!.querySelector<HTMLElement>(".favorite-stamp");
    expect(footer).toContainElement(stamp);
    expect(row?.querySelector(".item-meta .favorite-stamp")).toBeNull();

    vi.useFakeTimers();
    completeLongPress(row!, 21);

    expect(row).toHaveClass("is-favorite");
    expect(row).toHaveClass("favorite-triggered");
    expect(row).toHaveClass("favorite-triggered-favorite");
    expect(row?.querySelectorAll(".favorite-stamp")).toHaveLength(1);
    expect(row?.querySelector(".pin-entry")).toBeNull();
    expect(screen.queryByRole("button", { name: "history.unpin" })).toBeNull();
  });

  it("keeps the footer stamp transient while an unfavorite fades out", async () => {
    defaultEntryPinned = true;
    render(<History />);

    const row = (await screen.findByText(entry.description))
      .closest<HTMLElement>(".history-item");
    expect(row).not.toBeNull();
    expect(row).toHaveClass("is-favorite");

    vi.useFakeTimers();
    completeLongPress(row!, 22);

    expect(row).not.toHaveClass("is-favorite");
    expect(row).toHaveClass("favorite-triggered");
    expect(row).toHaveClass("favorite-triggered-unfavorite");
    act(() => vi.advanceTimersByTime(549));
    expect(row).toHaveClass("favorite-triggered");
    act(() => vi.advanceTimersByTime(1));
    expect(row).not.toHaveClass("favorite-triggered");
  });

  it("protects a favorite from the history context-menu deletion path", async () => {
    defaultEntryPinned = true;
    render(<History />);

    const row = (await screen.findByText(entry.description))
      .closest<HTMLElement>(".history-item");
    expect(row).not.toBeNull();
    invokeMock.mockClear();

    fireEvent.contextMenu(row!);

    await waitFor(() => {
      expect(screen.getByText("history.favoriteProtected")).toBeInTheDocument();
    });
    expect(invokeMock).not.toHaveBeenCalledWith("delete_entry", { id: entry.id });
    expect(invokeMock).not.toHaveBeenCalledWith("delete_favorite_entry", { id: entry.id });
  });

  it("does not delete a logical item while its favorite mutation is in flight", async () => {
    const batchEntries = [
      {
        ...entry,
        id: 8,
        type: "file",
        description: "pending-a.txt",
        category: "file",
        pinned: false,
        batch_id: "pending-batch",
        batch_index: 0,
        batch_total: 2,
        batch_count: 2,
        batch_status: "complete",
      },
      {
        ...entry,
        id: 9,
        type: "file",
        description: "pending-b.txt",
        category: "file",
        pinned: false,
        batch_id: "pending-batch",
        batch_index: 1,
        batch_total: 2,
        batch_count: 2,
        batch_status: "complete",
      },
    ];
    let resolveFavorite!: (value: { affected_ids: number[]; favorite: boolean }) => void;
    const favoriteResponse = new Promise<{ affected_ids: number[]; favorite: boolean }>(
      (resolve) => { resolveFavorite = resolve; },
    );
    invokeMock.mockImplementation((command: string) => {
      switch (command) {
        case "get_settings":
          return Promise.resolve({ progress_bar_enabled: true });
        case "get_history_page":
          return Promise.resolve({ entries: batchEntries, total: 2, has_more: false });
        case "set_history_favorite":
          return favoriteResponse;
        case "get_history_capabilities":
          return Promise.resolve({
            classifier_version: 1,
            categories: ["text", "image", "file"],
            multiple_labels: true,
            date_range_filter: true,
          });
        case "get_migration_diagnostics":
          return Promise.resolve({ unresolved_count: 0 });
        default:
          return defaultInvoke(command);
      }
    });

    render(<History />);
    const sibling = (await screen.findByText("pending-b.txt"))
      .closest<HTMLElement>(".history-item");
    const firstRow = (await screen.findByText("pending-a.txt"))
      .closest<HTMLElement>(".history-item");
    vi.useFakeTimers();
    completeLongPress(firstRow!, 22);
    vi.useRealTimers();
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("set_history_favorite", {
        id: 8,
        favorite: true,
      });
    });
    await waitFor(() => {
      expect(document.querySelectorAll(".history-item.is-favorite")).toHaveLength(2);
    });
    expect(sibling).toHaveClass("is-favorite");
    expect(document.querySelector(".pin-entry")).toBeNull();

    // A refresh started while the mutation is pending can still return the
    // pre-mutation database snapshot. It must not visually undo the completed
    // long-press fill while the write is in flight.
    const historyCallCountBeforeRefresh = invokeMock.mock.calls
      .filter(([command]) => command === "get_history_page").length;
    fireEvent.click(screen.getByRole("button", {
      name: "history.categoryFilter: history.category.all",
    }));
    fireEvent.click(screen.getByRole("option", { name: "history.category.file" }));
    await waitFor(() => {
      expect(invokeMock.mock.calls
        .filter(([command]) => command === "get_history_page").length)
        .toBeGreaterThan(historyCallCountBeforeRefresh);
    });
    expect(sibling).toHaveClass("is-favorite");

    fireEvent.contextMenu(sibling!);
    expect(invokeMock).not.toHaveBeenCalledWith("delete_entry", { id: 9 });
    expect(invokeMock).not.toHaveBeenCalledWith("delete_favorite_entry", { id: 9 });

    resolveFavorite({ affected_ids: [8, 9], favorite: true });
    expect(document.querySelector(".pin-entry")).toBeNull();
  });

  it("reverts the optimistic favorite tint when the update fails", async () => {
    let rejectFavorite!: (reason?: unknown) => void;
    const favoriteResponse = new Promise<never>((_, reject) => {
      rejectFavorite = reject;
    });
    invokeMock.mockImplementation((command: string) => {
      switch (command) {
        case "get_settings":
          return Promise.resolve({ progress_bar_enabled: true });
        case "get_history_page":
          return Promise.resolve({
            entries: [{ ...entry, pinned: false }],
            total: 1,
            has_more: false,
          });
        case "set_history_favorite":
          return favoriteResponse;
        case "get_history_capabilities":
          return Promise.resolve({
            classifier_version: 1,
            categories: ["text", "image", "file"],
            multiple_labels: true,
            date_range_filter: true,
          });
        case "get_migration_diagnostics":
          return Promise.resolve({ unresolved_count: 0 });
        default:
          return defaultInvoke(command);
      }
    });
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => undefined);

    render(<History />);
    const row = (await screen.findByText(entry.description))
      .closest<HTMLElement>(".history-item");
    expect(row).not.toBeNull();

    vi.useFakeTimers();
    completeLongPress(row!, 23);
    vi.useRealTimers();
    await waitFor(() => {
      expect(row).toHaveClass("is-favorite");
      expect(row).toHaveClass("favorite-triggered");
    });

    rejectFavorite(new Error("write failed"));
    await waitFor(() => {
      expect(row).not.toHaveClass("is-favorite");
      expect(row?.querySelector(".favorite-stamp")).not.toBeNull();
      expect(row?.querySelector(".pin-entry")).toBeNull();
      expect(screen.getByText("history.actionFailed")).toBeInTheDocument();
    });
    expect(consoleError).toHaveBeenCalledWith(
      "Favorite update failed:",
      expect.any(Error),
    );
    consoleError.mockRestore();
  });

  it("opens the separate favorites window from history", async () => {
    render(<History />);
    await screen.findByText(entry.description);

    invokeMock.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "favorites.open" }));

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("open_favorites_window");
    });
  });

  it("queries and deletes entries through the favorites collection", async () => {
    defaultEntryPinned = true;
    render(<Favorites />);

    const row = (await screen.findByText(entry.description))
      .closest<HTMLElement>(".history-item");
    expect(row).not.toBeNull();
    expect(invokeMock).toHaveBeenCalledWith(
      "get_history_page",
      expect.objectContaining({ collection: "favorites" }),
    );

    invokeMock.mockClear();
    fireEvent.contextMenu(row!);

    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("delete_favorite_entry", { id: entry.id });
    });
    expect(invokeMock).not.toHaveBeenCalledWith("delete_entry", { id: entry.id });
  });

  it("labels favorites distinctly without exposing the history pin control", async () => {
    render(<Favorites />);

    await screen.findByText(entry.description);
    expect(screen.getByText("favorites.title")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "history.pinWindow" })).toBeNull();
    expect(screen.queryByRole("button", { name: "history.unpinWindow" })).toBeNull();
  });

  it("closes the detached preview before handling a system history close", async () => {
    onCloseRequestedMock.mockImplementation(() => Promise.resolve(stopListening));
    render(<History />);
    await screen.findByText(entry.description);

    const handler = onCloseRequestedMock.mock.calls.at(-1)?.[0] as
      | ((event: { preventDefault: () => void }) => void)
      | undefined;
    expect(handler).toBeTypeOf("function");
    const preventDefault = vi.fn();
    handler?.({ preventDefault });

    expect(preventDefault).toHaveBeenCalledOnce();
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("close_preview_window", { owner: "history" });
      expect(invokeMock).toHaveBeenCalledWith("close_history_window");
    });
  });

  it("closes only the favorites-owned preview on a favorites window close", async () => {
    onCloseRequestedMock.mockImplementation(() => Promise.resolve(stopListening));
    render(<Favorites />);
    await screen.findByText(entry.description);

    const handler = onCloseRequestedMock.mock.calls.at(-1)?.[0] as
      | ((event: { preventDefault: () => void }) => void)
      | undefined;
    const preventDefault = vi.fn();
    handler?.({ preventDefault });

    expect(preventDefault).toHaveBeenCalledOnce();
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("close_preview_window", { owner: "favorites" });
      expect(invokeMock).toHaveBeenCalledWith("close_favorites_window");
    });
    expect(invokeMock).not.toHaveBeenCalledWith("close_history_window");
  });

  function deliverWarningSnapshots(warnings: Array<Record<string, unknown>>) {
    let index = 0;
    const originalInvoke = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string) => {
      if (command === "wait_runtime_snapshot") {
        if (index >= warnings.length) return new Promise(() => undefined);
        const sync_warning = warnings[index];
        index += 1;
        return Promise.resolve({
          revision: index,
          history_version: 1,
          progress: null,
          notifications: [],
          sync_warning,
        });
      }
      if (command === "ack_sync_warning") return Promise.resolve(true);
      return originalInvoke(command);
    });
  }

  function setVisibility(state: "visible" | "hidden") {
    Object.defineProperty(document, "visibilityState", { value: state, configurable: true });
    act(() => {
      document.dispatchEvent(new Event("visibilitychange"));
    });
  }

  it.each([
    ["expired_event", "history.syncExpired:peer-a"],
    ["capture_origin_unknown", "history.captureOriginUnknown"],
    ["capture_not_shared", "history.captureNotShared"],
    ["receive_not_saved", "history.receiveNotSaved"],
  ])("presents and acknowledges the visible %s warning by its own id", async (kind, messageKey) => {
    setVisibility("visible");
    deliverWarningSnapshots([
      { id: 7, kind, peer: "peer-a", occurred_at_ms: 1 },
    ]);

    render(<History />);
    await screen.findByText(messageKey);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("ack_sync_warning", { id: 7 });
    });
  });

  it("does not consume a sync warning while the window is hidden", async () => {
    // The daemon keeps the warning readable until a window that can show it
    // acknowledges it, so a hidden or tray-only window must leave it alone: showing
    // it to nobody and then acking it would swallow it exactly as the old
    // destructive read did.
    setVisibility("hidden");
    const warning = { id: 11, kind: "expired_event", peer: "peer-a", occurred_at_ms: 1 };
    const snapshot = (revision: number) => ({
      revision,
      history_version: 1,
      progress: null,
      notifications: [],
      sync_warning: warning,
    });
    // The first snapshot arrives while hidden; the second is released only once the
    // window becomes visible again.
    let release: (() => void) | undefined;
    let calls = 0;
    const originalInvoke = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string) => {
      if (command === "wait_runtime_snapshot") {
        calls += 1;
        if (calls === 1) return Promise.resolve(snapshot(1));
        return new Promise(resolve => {
          release = () => resolve(snapshot(2));
        });
      }
      if (command === "ack_sync_warning") return Promise.resolve(true);
      return originalInvoke(command);
    });

    render(<History />);
    await waitFor(() => {
      expect(calls).toBeGreaterThanOrEqual(1);
    });
    await act(async () => {
      await Promise.resolve();
    });
    expect(invokeMock).not.toHaveBeenCalledWith("ack_sync_warning", expect.anything());

    setVisibility("visible");
    await waitFor(() => {
      expect(calls).toBeGreaterThanOrEqual(2);
    });
    await act(async () => {
      release?.();
      await Promise.resolve();
    });
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("ack_sync_warning", { id: 11 });
    });
  });

  it("keeps a suppressed warning pending until the notice is rendered after cooldown", async () => {
    setVisibility("visible");
    let now = 100000;
    vi.spyOn(Date, "now").mockImplementation(() => now);
    let release: ((value: unknown) => void) | undefined;
    const originalInvoke = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string) => {
      if (command === "wait_runtime_snapshot") return new Promise(resolve => { release = resolve; });
      if (command === "ack_sync_warning") return Promise.resolve(true);
      return originalInvoke(command);
    });
    render(<History />);
    await waitFor(() => expect(release).toBeDefined());
    const deliver = async (id: number) => {
      const send = release!; release = undefined;
      await act(async () => {
        send({revision:id,history_version:1,progress:null,notifications:[],sync_warning:{id,kind:"expired_event",peer:`peer-${id}`,occurred_at_ms:now}});
        await Promise.resolve();
      });
      await waitFor(() => expect(release).toBeDefined());
    };
    await deliver(101);
    await waitFor(() => expect(document.body.textContent).toContain("peer-101"));
    now += 4000;
    await deliver(102);
    await waitFor(() => expect(document.body.textContent).toContain("peer-102"));
    now += 4001;
    await deliver(103);
    expect(document.body.textContent).not.toContain("peer-103");
    expect(invokeMock).not.toHaveBeenCalledWith("ack_sync_warning", {id:103});
    now += 1500;
    await waitFor(() => expect(document.body.textContent).toContain("peer-103"), {timeout:2500});
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("ack_sync_warning", {id:103}));
  });

  it("uses one blocking runtime snapshot instead of legacy high-frequency polls", async () => {
    render(<History />);
    await screen.findByText(entry.description);

    expect(invokeMock).toHaveBeenCalledWith("wait_runtime_snapshot", {
      sinceRevision: 0,
      waitMs: 2500,
      sinceNotificationId: 0,
    });
    expect(invokeMock).not.toHaveBeenCalledWith("get_version");
    expect(invokeMock).not.toHaveBeenCalledWith("get_file_progress");
    expect(invokeMock).not.toHaveBeenCalledWith("get_sync_warning");
  });

  it("retries a failed history refresh when the next snapshot has the same history version", async () => {
    const fallback = invokeMock.getMockImplementation()!;
    let deliverSnapshot: ((snapshot: unknown) => void) | undefined;
    let refreshAttempts = 0;
    let refreshing = false;
    const replacement = { ...entry, id: 18, description: "Recovered history refresh" };
    const error = vi.spyOn(console, "error").mockImplementation(() => undefined);
    invokeMock.mockImplementation((command: string, args: unknown) => {
      if (command === "wait_runtime_snapshot") {
        return new Promise(resolve => { deliverSnapshot = resolve; });
      }
      if (command === "get_history_page" && refreshing) {
        refreshAttempts += 1;
        if (refreshAttempts === 1) return Promise.reject(new Error("temporary history failure"));
        return Promise.resolve({ entries: [replacement], total: 1, has_more: false });
      }
      return fallback(command, args);
    });
    const send = async (revision: number) => {
      await waitFor(() => expect(deliverSnapshot).toBeDefined());
      const deliver = deliverSnapshot!;
      deliverSnapshot = undefined;
      await act(async () => {
        deliver({ revision, history_version: 19, progress: null, notifications: [], sync_warning: null });
      });
    };
    await act(async () => { render(<History />); });
    expect(screen.getByText(entry.description)).toBeInTheDocument();
    refreshing = true;

    await send(1);
    expect(error).toHaveBeenCalledWith("Failed to load history:", expect.any(Error));
    expect(await screen.findByText(entry.description)).toBeInTheDocument();
    expect(refreshAttempts).toBe(1);
    await send(1);
    expect(await screen.findByText(replacement.description)).toBeInTheDocument();
    await send(2);
    expect(refreshAttempts).toBe(2);
  });

  it("selects a row and opens the independent preview window with Space", async () => {
    render(<History />);

    const item = await screen.findByText(entry.description);
    const row = item.closest<HTMLElement>(".history-item");
    expect(row).not.toBeNull();

    // The search field starts focused, so Space there must remain ordinary
    // text-entry input and must not open a preview.
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    const searchSpace = new KeyboardEvent("keydown", {
      key: " ",
      code: "Space",
      bubbles: true,
      cancelable: true,
    });
    search.dispatchEvent(searchSpace);
    expect(searchSpace.defaultPrevented).toBe(false);
    expect(invokeMock).not.toHaveBeenCalledWith("open_preview_window", expect.anything());

    // Capability arrival may reload already visible rows. Flush the click and
    // pending load effects before sending the single keyboard action.
    await act(async () => { fireEvent.click(row!); });
    expect(row).toHaveClass("focused");
    expect(row).toHaveAttribute("data-focused", "true");
    expect(document.querySelector(".app")).toHaveAttribute("data-focused-entry-id", String(entry.id));

    const openSpace = new KeyboardEvent("keydown", {
      key: " ",
      code: "Space",
      bubbles: true,
      cancelable: true,
    });
    document.dispatchEvent(openSpace);
    expect(openSpace.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("open_preview_window", {
        request: { entryId: entry.id, batchId: null, owner: "history", takeFocus: false },
      });
    });

    invokeMock.mockClear();
    const closeEscape = new KeyboardEvent("keydown", {
      key: "Escape",
      code: "Escape",
      bubbles: true,
      cancelable: true,
    });
    document.dispatchEvent(closeEscape);
    expect(closeEscape.defaultPrevented).toBe(true);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("close_preview_window", { owner: "history" }));
    invokeMock.mockClear();

    const reopenSpace = new KeyboardEvent("keydown", {
      key: " ",
      code: "Space",
      bubbles: true,
      cancelable: true,
    });
    document.dispatchEvent(reopenSpace);
    expect(reopenSpace.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("open_preview_window", {
        request: { entryId: entry.id, batchId: null, owner: "history", takeFocus: false },
      });
    });

    // Keeping a row selected must not make Space steal focus back from the
    // search field if the user clicks it again.
    search.focus();
    const focusedSearchSpace = new KeyboardEvent("keydown", {
      key: " ",
      code: "Space",
      bubbles: true,
      cancelable: true,
    });
    search.dispatchEvent(focusedSearchSpace);
    expect(focusedSearchSpace.defaultPrevented).toBe(false);
    expect(invokeMock).toHaveBeenCalledTimes(1);
  });

  it("ignores preview shortcuts with modifiers and key auto-repeat", async () => {
    render(<History />);
    const row = (await screen.findByText(entry.description)).closest<HTMLElement>(".history-item");
    expect(row).not.toBeNull();
    fireEvent.click(row!);

    for (const options of [
      { ctrlKey: true },
      { altKey: true },
      { metaKey: true },
      { shiftKey: true },
      { repeat: true },
    ]) {
      const event = new KeyboardEvent("keydown", {
        key: " ",
        code: "Space",
        bubbles: true,
        cancelable: true,
        ...options,
      });
      document.dispatchEvent(event);
      expect(event.defaultPrevented).toBe(false);
    }
    expect(invokeMock).not.toHaveBeenCalledWith("open_preview_window", expect.anything());

    expect(screen.queryByTitle("history.pin")).toBeNull();
  });

  it("keeps search and filters in one compact toolbar", async () => {
    render(<History />);

    await screen.findByText(entry.description);
    const toolbar = document.querySelector(".history-toolbar");
    expect(toolbar).not.toBeNull();
    expect(toolbar).toContainElement(screen.getByPlaceholderText("history.searchPlaceholder"));
    expect(toolbar).toContainElement(screen.getByTestId("category-filter"));
    expect(toolbar).toContainElement(screen.getByTestId("date-filter"));

    const categoryTrigger = screen.getByRole("button", {
      name: "history.categoryFilter: history.category.all",
    });
    expect(categoryTrigger).not.toHaveAttribute("title");
    fireEvent.click(categoryTrigger);
    expect(categoryTrigger).toHaveAttribute("aria-expanded", "true");
    expect(categoryTrigger).not.toHaveAttribute("title");
    fireEvent.click(screen.getByRole("option", { name: "history.category.image" }));
    expect(screen.getByRole("button", {
      name: "history.categoryFilter: history.category.image",
    })).toHaveClass("is-filtered");
  });

  it("limits page-entry animation to the first visible rows", async () => {
    const pageEntries = Array.from({ length: 20 }, (_, index) => ({
      ...entry,
      id: 100 + index,
      description: `page-entry-${index + 1}`,
      data_hash: `hash-${index + 1}`,
    }));
    invokeMock.mockImplementation((command: string) => {
      switch (command) {
        case "get_settings":
          return Promise.resolve({ progress_bar_enabled: true });
        case "get_history_page":
          return Promise.resolve({ entries: pageEntries, total: pageEntries.length, has_more: false });
        case "get_history_capabilities":
          return Promise.resolve({
            classifier_version: 1,
            categories: ["text", "image", "file"],
            multiple_labels: true,
            date_range_filter: true,
          });
        case "get_migration_diagnostics":
          return Promise.resolve({ unresolved_count: 0 });
        case "get_version":
          return Promise.resolve({ version: 0 });
        case "get_file_progress":
          return Promise.resolve({ active: false });
        default:
          return defaultInvoke(command);
      }
    });

    render(<History />);
    await screen.findByText("page-entry-20");

    const rows = [...document.querySelectorAll<HTMLElement>(".history-item")];
    const animatedRows = rows.filter((row) => row.classList.contains("page-enter-item"));
    expect(rows).toHaveLength(20);
    expect(animatedRows).toHaveLength(12);
    expect(animatedRows[0]).toHaveStyle({ animationDelay: "0ms" });
    expect(animatedRows[11]).toHaveStyle({ animationDelay: "220ms" });
    expect(rows[12]).not.toHaveClass("page-enter-item");
  });

  it("keeps retained rows mounted when a context-menu delete refreshes the page", async () => {
    const pageEntries = Array.from({ length: 4 }, (_, index) => ({
      ...entry,
      id: 200 + index,
      description: `delete-page-${index + 1}`,
      data_hash: `delete-hash-${index + 1}`,
    }));
    let deleted = false;
    invokeMock.mockImplementation((command: string) => {
      switch (command) {
        case "get_settings":
          return Promise.resolve({ progress_bar_enabled: true });
        case "get_history_page":
          return Promise.resolve({
            entries: deleted ? pageEntries.slice(1) : pageEntries.slice(0, 3),
            total: deleted ? 3 : 4,
            has_more: false,
          });
        case "delete_entry":
          deleted = true;
          return Promise.resolve(undefined);
        case "get_history_capabilities":
          return Promise.resolve({
            classifier_version: 1,
            categories: ["text", "image", "file"],
            multiple_labels: true,
            date_range_filter: true,
          });
        case "get_migration_diagnostics":
          return Promise.resolve({ unresolved_count: 0 });
        case "get_version":
          return Promise.resolve({ version: 0 });
        case "get_file_progress":
          return Promise.resolve({ active: false });
        default:
          return defaultInvoke(command);
      }
    });

    render(<History />);
    const retainedRow = (await screen.findByText("delete-page-2"))
      .closest<HTMLElement>(".history-item");
    const deletedRow = screen.getByText("delete-page-1")
      .closest<HTMLElement>(".history-item");
    expect(retainedRow).not.toBeNull();
    expect(deletedRow).not.toBeNull();

    fireEvent.contextMenu(deletedRow!);

    await waitFor(() => {
      expect(screen.queryByText("delete-page-1")).toBeNull();
      expect(screen.getByText("delete-page-4")).toBeInTheDocument();
    });
    expect(screen.getByText("delete-page-2").closest(".history-item"))
      .toBe(retainedRow);
    expect(screen.getByText("delete-page-4").closest(".history-item"))
      .not.toHaveClass("is-new");
  });

  it.each(["all", "favorites"] as const)("shows a single file without batch controls in %s", async (collection) => {
    const single = {
      ...entry, id: 2809, type: "file", description: "single-file.md",
      category: "file", categories: ["file"], batch_id: "single-file-batch",
      batch_index: 0, batch_count: 1, batch_total: 1, batch_status: "complete",
    };
    invokeMock.mockImplementation((command: string) => {
      if (command === "get_history_page") {
        return Promise.resolve({ entries: [single], total: 1, has_more: false });
      }
      return defaultInvoke(command);
    });
    render(<History collection={collection} />);
    const row = (await screen.findByText("single-file.md")).closest<HTMLElement>(".history-item");
    expect(screen.queryByRole("button", { name: "history.copyAll" })).toBeNull();
    expect(screen.queryByText("1 history.files")).toBeNull();
    invokeMock.mockClear();
    fireEvent.doubleClick(row!);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("restore_entry", { id: 2809 }));
    expect(invokeMock).not.toHaveBeenCalledWith("restore_file_batch", expect.anything());
  });

  it("offers copy-all for complete batches and updates every favorite batch row", async () => {
    const batchEntries = [
      {
        ...entry,
        id: 11,
        type: "file",
        description: "report.pdf",
        category: "file",
        categories: ["file"],
        pinned: false,
        batch_id: "batch-1",
        batch_index: 0,
        batch_total: 2,
        batch_count: 2,
        batch_status: "complete",
      },
      {
        ...entry,
        id: 12,
        type: "file",
        description: "notes.txt",
        category: "file",
        categories: ["file"],
        pinned: false,
        batch_id: "batch-1",
        batch_index: 1,
        batch_total: 2,
        batch_count: 2,
        batch_status: "complete",
      },
    ];
    invokeMock.mockImplementation((command: string) => {
      switch (command) {
        case "get_settings":
          return Promise.resolve({ progress_bar_enabled: true });
        case "get_history_page":
          return Promise.resolve({ entries: batchEntries, total: batchEntries.length, has_more: false });
        case "set_history_favorite":
          return Promise.resolve({ affected_ids: [11, 12], favorite: true });
        case "get_history_capabilities":
          return Promise.resolve({
            classifier_version: 1,
            categories: ["text", "image", "file"],
            multiple_labels: true,
            date_range_filter: true,
          });
        case "get_migration_diagnostics":
          return Promise.resolve({ unresolved_count: 0 });
        case "get_version":
          return Promise.resolve({ version: 0 });
        case "get_file_progress":
          return Promise.resolve({ active: false });
        default:
          return defaultInvoke(command);
      }
    });

    render(<History />);
    const copyAll = await screen.findByRole("button", { name: "history.copyAll" });
    invokeMock.mockClear();
    fireEvent.click(copyAll);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("restore_file_batch", { batchId: "batch-1" });
    });

    invokeMock.mockClear();
    const firstRow = (await screen.findByText("report.pdf"))
      .closest<HTMLElement>(".history-item");
    vi.useFakeTimers();
    completeLongPress(firstRow!, 24);
    vi.useRealTimers();
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("set_history_favorite", {
        id: 11,
        favorite: true,
      });
    });
    await waitFor(() => {
      expect(document.querySelectorAll(".history-item.is-favorite")).toHaveLength(2);
    });
    expect(document.querySelector(".pin-entry")).toBeNull();
  });

  it("collapses file batches to two rows and expands them on demand", async () => {
    const batchEntries = Array.from({ length: 6 }, (_, index) => ({
      ...entry,
      id: 20 + index,
      type: "file",
      description: `batch-file-${index + 1}`,
      category: "file",
      categories: ["file"],
      pinned: false,
      batch_id: "batch-large",
      batch_index: index,
      batch_total: 6,
      batch_count: 6,
      batch_status: "complete",
    }));
    invokeMock.mockImplementation((command: string) => {
      switch (command) {
        case "get_settings":
          return Promise.resolve({ progress_bar_enabled: true });
        case "get_history_page":
          return Promise.resolve({ entries: batchEntries, total: batchEntries.length, has_more: false });
        case "get_history_capabilities":
          return Promise.resolve({
            classifier_version: 1,
            categories: ["text", "image", "file"],
            multiple_labels: true,
            date_range_filter: true,
          });
        case "get_migration_diagnostics":
          return Promise.resolve({ unresolved_count: 0 });
        case "get_version":
          return Promise.resolve({ version: 0 });
        case "get_file_progress":
          return Promise.resolve({ active: false });
        default:
          return defaultInvoke(command);
      }
    });

    render(<History />);
    const showMore = await screen.findByRole("button", { name: "history.showMore (4)" });
    expect(screen.getByText("batch-file-2")).toBeInTheDocument();
    expect(screen.queryByText("batch-file-3")).toBeNull();

    fireEvent.click(showMore);
    expect(await screen.findByText("batch-file-6")).toBeInTheDocument();
    expect(screen.getByText("batch-file-3").closest(".history-item"))
      .toHaveClass("batch-expanded-item");
    expect(screen.getByText("batch-file-3").closest(".history-item"))
      .toHaveStyle({ animationDelay: "0ms" });
    expect(screen.getByText("batch-file-6").closest(".history-item"))
      .toHaveStyle({ animationDelay: "36ms" });

    fireEvent.click(screen.getByRole("button", { name: "history.showLess" }));
    expect(screen.queryByText("batch-file-3")).toBeNull();
  });

  it("previews the first item of a collapsed batch and each item after expansion", async () => {
    const batchEntries = Array.from({ length: 5 }, (_, index) => ({
      ...entry,
      id: 60 + index,
      type: "file",
      description: `preview-batch-${index + 1}`,
      category: "file",
      categories: ["file"],
      pinned: false,
      batch_id: "preview-batch",
      batch_index: index,
      batch_total: 5,
      batch_count: 5,
      batch_status: "complete",
    }));
    invokeMock.mockImplementation((command: string) => {
      switch (command) {
        case "get_settings":
          return Promise.resolve({ progress_bar_enabled: true });
        case "get_history_page":
          return Promise.resolve({ entries: batchEntries, total: batchEntries.length, has_more: false });
        case "get_history_capabilities":
          return Promise.resolve({
            classifier_version: 1,
            categories: ["text", "image", "file"],
            multiple_labels: true,
            date_range_filter: true,
          });
        case "get_migration_diagnostics":
          return Promise.resolve({ unresolved_count: 0 });
        case "get_version":
          return Promise.resolve({ version: 0 });
        case "get_file_progress":
          return Promise.resolve({ active: false });
        default:
          return defaultInvoke(command);
      }
    });

    render(<History />);
    const secondRow = (await screen.findByText("preview-batch-2")).closest<HTMLElement>(".history-item");
    expect(secondRow).not.toBeNull();
    fireEvent.click(secondRow!);
    const collapsedSpace = new KeyboardEvent("keydown", {
      key: " ",
      code: "Space",
      bubbles: true,
      cancelable: true,
    });
    document.dispatchEvent(collapsedSpace);
    expect(collapsedSpace.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("open_preview_window", {
        request: { entryId: 60, batchId: "preview-batch", owner: "history", takeFocus: false },
      });
    });

    invokeMock.mockClear();
    fireEvent.click(screen.getByRole("button", { name: "history.showMore (3)" }));
    const fourthRow = (await screen.findByText("preview-batch-4")).closest<HTMLElement>(".history-item");
    expect(fourthRow).not.toBeNull();
    fireEvent.click(fourthRow!);
    const expandedSpace = new KeyboardEvent("keydown", {
      key: " ",
      code: "Space",
      bubbles: true,
      cancelable: true,
    });
    document.dispatchEvent(expandedSpace);
    expect(expandedSpace.defaultPrevented).toBe(true);
    await waitFor(() => {
      expect(invokeMock).toHaveBeenCalledWith("open_preview_window", {
        request: { entryId: 63, batchId: null, owner: "history", takeFocus: false },
      });
    });
  });

  it("shows the received and expected counts for an incomplete batch", async () => {
    const batchEntries = Array.from({ length: 3 }, (_, index) => ({
      ...entry,
      id: 40 + index,
      type: "file",
      description: `partial-file-${index + 1}`,
      category: "file",
      categories: ["file"],
      pinned: false,
      batch_id: "batch-partial",
      batch_index: index,
      batch_total: 4,
      batch_count: 3,
      batch_status: "incomplete",
    }));
    invokeMock.mockImplementation((command: string) => {
      switch (command) {
        case "get_settings":
          return Promise.resolve({ progress_bar_enabled: true });
        case "get_history_page":
          return Promise.resolve({ entries: batchEntries, total: batchEntries.length, has_more: false });
        case "get_history_capabilities":
          return Promise.resolve({
            classifier_version: 1,
            categories: ["text", "image", "file"],
            multiple_labels: true,
            date_range_filter: true,
          });
        case "get_migration_diagnostics":
          return Promise.resolve({ unresolved_count: 0 });
        case "get_version":
          return Promise.resolve({ version: 0 });
        case "get_file_progress":
          return Promise.resolve({ active: false });
        default:
          return defaultInvoke(command);
      }
    });

    render(<History />);
    expect(await screen.findByText("3/4 history.files")).toBeInTheDocument();
    expect(screen.getByText("history.incomplete")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "history.copyAll" })).toBeNull();
    expect(screen.getByRole("button", { name: "history.showMore (1)" })).toBeInTheDocument();
  });
  it("starts in the list; F enters search and first search Down hands off without skipping", async () => {
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: [entry, { ...entry, id: 8, description: "second" }], total: 2, has_more: false })
      : base(command, args));
    render(<History />);
    const first = (await screen.findByText(entry.description)).closest(".history-item")!;
    await waitFor(() => expect(first).toHaveAttribute("aria-selected", "true"));
    const search = screen.getByPlaceholderText("history.searchPlaceholder") as HTMLInputElement;
    expect(document.querySelector(".history-list")).toHaveFocus();
    fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" });
    expect(screen.getByText("second").closest(".history-item")).toHaveAttribute("aria-selected", "true");
    fireEvent.keyDown(document.activeElement!, { key: "f" });
    expect(search).toHaveFocus();
    fireEvent.keyDown(search, { key: "ArrowDown" });
    expect(document.querySelector(".history-list")).toHaveFocus();
    expect(first).toHaveAttribute("aria-selected", "true");
    fireEvent.keyDown(document.activeElement!, { key: "ArrowDown", repeat: true });
    expect(screen.getByText("second").closest(".history-item")).toHaveAttribute("aria-selected", "true");
    fireEvent.keyDown(document.activeElement!, { key: "ArrowUp", repeat: true });
    expect(first).toHaveAttribute("aria-selected", "true");
    fireEvent.keyDown(document.activeElement!, { key: "ArrowUp" });
    expect(search).toHaveFocus();
    fireEvent.change(search, { target: { value: "query" } });
    fireEvent.keyDown(search, { key: "f", ctrlKey: true });
    expect(search.selectionStart).toBe(0);
    expect(search.selectionEnd).toBe(5);
  });

  it("numbers only six rows and restores the sixth stable ID once through the normal close path", async () => {
    const base = invokeMock.getMockImplementation()!;
    const ids = [92, 14, 200, 3, 81, 13, 400];
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: ids.map(id => ({ ...entry, id, description: `number-${id}` })), total: 7, has_more: false })
      : base(command, args));
    render(<History />);
    await screen.findByText("number-400");
    expect([...document.querySelectorAll(".history-shortcut")].map(node => node.textContent)).toEqual(["1", "2", "3", "4", "5", "6"]);
    const list = document.activeElement!;
    act(() => {
      fireEvent.keyDown(list, { key: "6", code: "Numpad6" });
      fireEvent.keyDown(list, { key: "1" });
      fireEvent.keyDown(list, { key: "Enter" });
    });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("restore_entry", { id: 13 }));
    expect(invokeMock.mock.calls.filter(([command]) => command === "restore_entry")).toHaveLength(1);
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("close_history_window"));
  });

  it("keeps digits and left/right in search and toolbar controls, rejecting modifiers and held keys", async () => {
    render(<History />);
    await screen.findByText(entry.description);
    const list = document.activeElement!;
    for (const event of [
      { key: "1", ctrlKey: true }, { key: "1", shiftKey: true },
      { key: "1", altKey: true }, { key: "1", repeat: true },
      { key: "1", isComposing: true }, { key: "1", keyCode: 229 },
      { key: "ArrowRight", repeat: true }, { key: "6" }, { key: "１" },
    ]) fireEvent.keyDown(list, event);
    fireEvent.keyDown(list, { key: "f" });
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    expect(search).toHaveFocus();
    for (const key of ["f", "1", "6", "ArrowLeft", "ArrowRight"]) {
      expect(fireEvent.keyDown(search, { key })).toBe(true);
    }
    fireEvent.change(search, { target: { value: "f123" } });
    expect(search).toHaveValue("f123");
    const toolbar = screen.getByRole("button", { name: "history.close" });
    act(() => toolbar.focus());
    for (const key of ["1", "ArrowRight", "f"]) fireEvent.keyDown(toolbar, { key });
    expect(toolbar).toHaveFocus();
    expect(invokeMock.mock.calls.some(([command]) => command === "restore_entry")).toBe(false);
  });

  it("numbers collapsed and expanded file rows in their actual rendered order", async () => {
    const base = invokeMock.getMockImplementation()!;
    const files = Array.from({ length: 4 }, (_, index) => ({
      ...entry, id: 40 + index, description: `shortcut-file-${index}`, type: "file",
      batch_id: "shortcuts", batch_index: index, batch_total: 4, batch_count: 4,
    }));
    const rows = [entry, ...files, { ...entry, id: 80, description: "after-batch" }, { ...entry, id: 81, description: "after-six" }];
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: rows, total: rows.length, has_more: false }) : base(command, args));
    render(<History />);
    const after = (await screen.findByText("after-batch")).closest(".history-item")!;
    expect(after.querySelector("kbd")).toHaveTextContent("4");
    expect(screen.queryByText("shortcut-file-2")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "history.showMore (2)" }));
    expect(after.querySelector("kbd")).toHaveTextContent("6");
    expect(screen.getByText("after-six").closest(".history-item")!.querySelector("kbd")).toBeNull();
    fireEvent.click(after);
    fireEvent.keyDown(document.activeElement!, { key: "6" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("restore_entry", { id: 80 }));
    expect(invokeMock.mock.calls.some(([command]) => command === "restore_file_batch")).toBe(false);
  });

  it("locks page turns synchronously, commits new numbering and selects the first row in both directions", async () => {
    const base = invokeMock.getMockImplementation()!;
    let finish!: (result: unknown) => void;
    invokeMock.mockImplementation((command: string, args: { offset?: number }) => {
      if (command === "get_history_page") {
        if (args.offset) return new Promise(resolve => { finish = resolve; });
        return Promise.resolve({ entries: [entry, { ...entry, id: 8, description: "first-page-last" }], total: 61, has_more: true });
      }
      return base(command, args);
    });
    render(<History />);
    await screen.findByText(entry.description);
    const list = document.activeElement!;
    act(() => {
      fireEvent.keyDown(list, { key: "ArrowRight" });
      fireEvent.keyDown(list, { key: "1" });
      fireEvent.keyDown(list, { key: "ArrowRight" });
    });
    await waitFor(() => expect(finish).toBeTypeOf("function"));
    expect(invokeMock.mock.calls.some(([command]) => command === "restore_entry")).toBe(false);
    expect(document.querySelector(".history-shortcut.is-active")).toBeNull();
    expect(invokeMock.mock.calls.filter(([command, args]) => command === "get_history_page" && (args as { offset?: number }).offset)).toHaveLength(1);
    await act(async () => finish({ entries: [{ ...entry, id: 90, description: "right-first" }], total: 61, has_more: true }));
    expect(screen.getByText("right-first").closest(".history-item")).toHaveAttribute("aria-selected", "true");
    expect(document.querySelector("kbd")).toHaveTextContent("1");
    fireEvent.keyDown(document.activeElement!, { key: "ArrowLeft" });
    const first = (await screen.findByText(entry.description)).closest(".history-item")!;
    await waitFor(() => expect(first).toHaveAttribute("aria-selected", "true"));
    expect(document.querySelector(".history-list")).toHaveFocus();
  });

  it("restores the committed page after a failed turn without an automatic retry loop", async () => {
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: { offset?: number }) => command === "get_history_page"
      ? args.offset ? Promise.reject(new Error("page unavailable"))
        : Promise.resolve({ entries: [entry], total: 31, has_more: true })
      : base(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    const initialLoads = invokeMock.mock.calls.filter(([command]) => command === "get_history_page").length;
    fireEvent.keyDown(document.activeElement!, { key: "ArrowRight" });
    await screen.findByText("history.loadError");
    await waitFor(() => expect(screen.getByRole("button", { name: "history.next" })).toBeEnabled());
    expect(document.querySelector(".page-info")).toHaveTextContent("1 / 2");
    expect(invokeMock.mock.calls.filter(([command]) => command === "get_history_page")).toHaveLength(initialLoads + 1);
    fireEvent.keyDown(document.activeElement!, { key: "1" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("restore_entry", { id: entry.id }));
  });

  it("F cancels an outstanding page and a late response cannot steal search or replace rows", async () => {
    const base = invokeMock.getMockImplementation()!;
    let finish!: (result: unknown) => void;
    invokeMock.mockImplementation((command: string, args: { offset?: number }) => command === "get_history_page"
      ? args.offset ? new Promise(resolve => { finish = resolve; })
        : Promise.resolve({ entries: [entry], total: 31, has_more: true })
      : base(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    fireEvent.keyDown(document.activeElement!, { key: "ArrowRight" });
    await waitFor(() => expect(finish).toBeTypeOf("function"));
    fireEvent.keyDown(document.activeElement!, { key: "f" });
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    expect(search).toHaveFocus();
    await act(async () => finish({ entries: [{ ...entry, id: 90, description: "cancelled-page" }], total: 31, has_more: false }));
    expect(screen.queryByText("cancelled-page")).toBeNull();
    expect(search).toHaveFocus();
    expect(document.querySelector(".page-info")).toHaveTextContent("1 / 2");
  });

  it("keeps an early search focus when the initial rows finally arrive", async () => {
    const base = invokeMock.getMockImplementation()!;
    let finish!: (result: unknown) => void;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? new Promise(resolve => { finish = resolve; }) : base(command, args));
    render(<History />);
    expect(document.querySelector(".history-list")).toHaveFocus();
    fireEvent.keyDown(document.activeElement!, { key: "f" });
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    expect(search).toHaveFocus();
    await act(async () => finish({ entries: [entry], total: 1, has_more: false }));
    expect(search).toHaveFocus();
    expect(document.querySelector(".history-shortcut.is-active")).toBeNull();
  });

  it("keeps the favorites search focus and excludes number/page shortcuts", async () => {
    render(<Favorites />);
    await screen.findByText(entry.description);
    expect(screen.getByPlaceholderText("history.searchPlaceholder")).toHaveFocus();
    expect(document.querySelector("kbd")).toBeNull();
    fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" });
    fireEvent.keyDown(document.activeElement!, { key: "1" });
    fireEvent.keyDown(document.activeElement!, { key: "ArrowRight" });
    expect(invokeMock.mock.calls.some(([command]) => command === "restore_entry")).toBe(false);
  });

  it("keeps IME composing, keyCode229 and compositionend grace out of navigation/restore/close", async () => {
    render(<History />);
    await screen.findByText(entry.description);
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    const now = vi.spyOn(Date, "now").mockReturnValue(1000);
    act(() => search.focus());
    fireEvent.compositionStart(search);
    for (const key of ["ArrowDown", "Enter", "Escape", " "]) fireEvent.keyDown(search, { key });
    expect(search).toHaveFocus();
    fireEvent.compositionEnd(search);
    fireEvent.keyDown(search, { key: "Enter" });
    fireEvent.keyDown(search, { key: "Escape" });
    now.mockReturnValue(1101);
    fireEvent.keyDown(search, { key: "ArrowDown", keyCode: 229 });
    fireEvent.keyDown(search, { key: "Enter", isComposing: true });
    expect(search).toHaveFocus();
    expect(invokeMock.mock.calls.filter(([command]) => ["restore_entry", "close_history_window"].includes(command))).toEqual([]);
    fireEvent.keyDown(search, { key: "ArrowDown" });
    expect(document.querySelector(".history-list")).toHaveFocus();
  });

  it("Delete removes the focused row once and keeps the adjacent row focused", async () => {
    const base = invokeMock.getMockImplementation()!;
    let rows = [entry, { ...entry, id: 8, description: "second" }, { ...entry, id: 9, description: "third" }];
    let finish!: () => void;
    invokeMock.mockImplementation((command: string, args: { id?: number }) => {
      if (command === "get_history_page") return Promise.resolve({ entries: rows, total: rows.length, has_more: false });
      if (command === "delete_entry") return new Promise<void>((resolve) => { finish = () => {
        rows = rows.filter((row) => row.id !== args.id); resolve();
      }; });
      return base(command, args);
    });
    render(<History />);
    await screen.findByText("third");
    fireEvent.keyDown(screen.getByPlaceholderText("history.searchPlaceholder"), { key: "ArrowDown" });
    fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" });
    fireEvent.keyDown(document.activeElement!, { key: "Delete" });
    fireEvent.keyDown(document.activeElement!, { key: "Delete" });
    fireEvent.keyDown(document.activeElement!, { key: "Delete", repeat: true });
    fireEvent.keyDown(document.activeElement!, { key: "Enter" });
    expect(invokeMock.mock.calls.filter(([command]) => command === "delete_entry")).toEqual([["delete_entry", { id: 8 }]]);
    expect(invokeMock.mock.calls.some(([command]) => command === "restore_entry")).toBe(false);
    await act(async () => finish());
    await waitFor(() => expect(screen.queryByText("second")).not.toBeInTheDocument());
    expect(screen.getByText("third").closest(".history-item")).toHaveAttribute("aria-selected", "true");
    expect(document.querySelector(".history-list")).toHaveFocus();
    expect(invokeMock.mock.calls.some(([command]) => command === "clear_history")).toBe(false);
  });

  it("Delete leaves search/editable controls, modifiers, repeats, IME and stale rows alone", async () => {
    render(<History />);
    await screen.findByText(entry.description);
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    fireEvent.keyDown(search, { key: "Delete" });
    fireEvent.keyDown(search, { key: "ArrowDown" });
    const list = document.activeElement!;
    for (const flags of [{ repeat: true }, { ctrlKey: true }, { shiftKey: true }, { metaKey: true }, { altKey: true }, { isComposing: true }, { keyCode: 229 }]) {
      fireEvent.keyDown(list, { key: "Delete", ...flags });
    }
    const button = screen.getByRole("button", { name: "history.categoryFilter: history.category.all" });
    fireEvent.keyDown(button, { key: "Delete" });
    fireEvent.change(search, { target: { value: "pending-query" } });
    fireEvent.keyDown(list, { key: "Delete" });
    expect(invokeMock.mock.calls.some(([command]) => command === "delete_entry")).toBe(false);
  });

  it("keyboard Delete protects favorites in history and deletes through the favorites API", async () => {
    defaultEntryPinned = true;
    const history = render(<History />);
    await screen.findByText(entry.description);
    fireEvent.keyDown(screen.getByPlaceholderText("history.searchPlaceholder"), { key: "ArrowDown" });
    fireEvent.keyDown(document.activeElement!, { key: "Delete" });
    expect(await screen.findByText("history.favoriteProtected")).toBeInTheDocument();
    expect(invokeMock.mock.calls.some(([command]) => command === "delete_entry")).toBe(false);
    history.unmount();
    render(<Favorites />);
    await screen.findByText(entry.description);
    fireEvent.keyDown(screen.getByPlaceholderText("history.searchPlaceholder"), { key: "ArrowDown" });
    fireEvent.keyDown(document.activeElement!, { key: "Delete" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("delete_favorite_entry", { id: entry.id }));
  });

  it("failed keyboard deletion keeps the selection and can be retried", async () => {
    const base = invokeMock.getMockImplementation()!;
    let fail = true;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "delete_entry"
      ? (fail ? Promise.reject(new Error("delete failed")) : Promise.resolve()) : base(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    fireEvent.keyDown(screen.getByPlaceholderText("history.searchPlaceholder"), { key: "ArrowDown" });
    fireEvent.keyDown(document.activeElement!, { key: "Delete" });
    await screen.findByText("history.actionFailed");
    expect(document.querySelector(".app")).toHaveAttribute("data-focused-entry-id", String(entry.id));
    fail = false;
    fireEvent.keyDown(document.activeElement!, { key: "Delete" });
    await waitFor(() => expect(invokeMock.mock.calls.filter(([command]) => command === "delete_entry")).toHaveLength(2));
  });

  it("restores once on Enter and only closes history/preview after success", async () => {
    let finish!: () => void;
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "restore_entry"
      ? new Promise<void>((resolve) => { finish = resolve; }) : base(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    await waitFor(() => expect(document.querySelector(".app")).toHaveAttribute("data-focused-entry-id", String(entry.id)));
    fireEvent.keyDown(search, { key: "Enter" });
    fireEvent.keyDown(search, { key: "Enter" });
    fireEvent.keyDown(search, { key: "Enter", repeat: true });
    expect(invokeMock.mock.calls.filter(([command]) => command === "restore_entry")).toHaveLength(1);
    expect(invokeMock).not.toHaveBeenCalledWith("close_history_window");
    await act(async () => finish());
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("close_history_window"));
    expect(invokeMock).toHaveBeenCalledWith("close_preview_window", { owner: "history" });
    const commands = invokeMock.mock.calls.map(([command]) => command);
    expect(commands.indexOf("restore_entry")).toBeLessThan(commands.indexOf("close_preview_window"));
    expect(commands.indexOf("close_preview_window")).toBeLessThan(commands.indexOf("close_history_window"));
    expect(commands.some((command) => /paste|send_input/i.test(command))).toBe(false);
  });

  it("Ctrl+Enter retains the window and restore failure retains query/selection for retry", async () => {
    const base = invokeMock.getMockImplementation()!;
    let fail = true;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "restore_entry"
      ? (fail ? Promise.reject(new Error("clipboard busy")) : Promise.resolve()) : base(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    await waitFor(() => expect(document.querySelector(".app")).toHaveAttribute("data-focused-entry-id", String(entry.id)));
    fireEvent.keyDown(search, { key: "Enter" });
    await screen.findByText("history.actionFailed");
    expect(document.querySelector(".app")).toHaveAttribute("data-focused-entry-id", String(entry.id));
    expect(search).toHaveValue("");
    fail = false;
    fireEvent.keyDown(search, { key: "Enter", ctrlKey: true });
    await screen.findByText("history.restored");
    expect(invokeMock.mock.calls.filter(([command]) => command === "restore_entry")).toHaveLength(2);
    expect(invokeMock.mock.calls.some(([command]) => command === "close_history_window")).toBe(false);
  });

  it("blocks restore during search debounce and ignores a late obsolete query result", async () => {
    const base = invokeMock.getMockImplementation()!;
    let finishOld!: (result: unknown) => void;
    let delayed = false;
    invokeMock.mockImplementation((command: string, args: { keyword?: string }) => {
      if (command === "get_history_page" && delayed) {
        if (args?.keyword === "old") return new Promise((resolve) => { finishOld = resolve; });
        if (args?.keyword === "new") return Promise.resolve({ entries: [{ ...entry, id: 9, description: "current-query" }], total: 1, has_more: false });
      }
      return base(command, args);
    });
    render(<History />);
    await screen.findByText(entry.description);
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    delayed = true;
    fireEvent.change(search, { target: { value: "old" } });
    fireEvent.keyDown(search, { key: "Enter" });
    await waitFor(() => expect(finishOld).toBeTypeOf("function"));
    fireEvent.change(search, { target: { value: "new" } });
    fireEvent.keyDown(search, { key: "Enter" });
    expect(invokeMock.mock.calls.some(([command]) => command === "restore_entry")).toBe(false);
    await screen.findByText("current-query");
    await act(async () => finishOld({ entries: [{ ...entry, id: 10, description: "obsolete" }], total: 1, has_more: false }));
    expect(screen.queryByText("obsolete")).not.toBeInTheDocument();
    expect(screen.getByText("current-query")).toBeInTheDocument();
  });

  it("navigates both page boundaries and returns page-zero first Up to search", async () => {
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: { offset?: number }) => {
      if (command === "get_history_page") return Promise.resolve({
        entries: args?.offset ? [{ ...entry, id: 90, description: "next-page" }] : [entry, { ...entry, id: 8, description: "last-page-zero" }],
        total: 51, has_more: !args?.offset,
      });
      return base(command, args);
    });
    render(<History />);
    await screen.findByText(entry.description);
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    fireEvent.keyDown(search, { key: "ArrowDown" });
    fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" });
    fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" });
    const next = (await screen.findByText("next-page")).closest(".history-item")!;
    await waitFor(() => expect(next).toHaveAttribute("aria-selected", "true"));
    fireEvent.keyDown(document.activeElement!, { key: "ArrowUp" });
    const previous = (await screen.findByText("last-page-zero")).closest(".history-item")!;
    await waitFor(() => expect(previous).toHaveAttribute("aria-selected", "true"));
    fireEvent.keyDown(document.activeElement!, { key: "ArrowUp" });
    fireEvent.keyDown(document.activeElement!, { key: "ArrowUp" });
    expect(search).toHaveFocus();
  });

  it("browse preview follows selection without activation; Tab deep-reads; close event clears it", async () => {
    const base = invokeMock.getMockImplementation()!;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "get_history_page"
      ? Promise.resolve({ entries: [entry, { ...entry, id: 8, description: "second" }], total: 2, has_more: false })
      : base(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    fireEvent.keyDown(screen.getByPlaceholderText("history.searchPlaceholder"), { key: "ArrowDown" });
    fireEvent.keyDown(document.activeElement!, { key: " ", code: "Space" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("open_preview_window", { request: { entryId: 7, batchId: null, owner: "history", takeFocus: false } }));
    expect(document.querySelector(".history-list")).toHaveFocus();
    fireEvent.keyDown(document.activeElement!, { key: "ArrowDown" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("open_preview_window", { request: { entryId: 8, batchId: null, owner: "history", takeFocus: false } }));
    fireEvent.keyDown(document.activeElement!, { key: "Tab" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("open_preview_window", { request: { entryId: 8, batchId: null, owner: "history", takeFocus: true } }));
    await act(async () => historyListeners.get("tailsync://preview-close")?.({ payload: {} }));
    expect(document.querySelector(".history-list")).toHaveFocus();
    invokeMock.mockClear();
    fireEvent.keyDown(document.activeElement!, { key: "ArrowUp" });
    await act(async () => {});
    expect(invokeMock).not.toHaveBeenCalledWith("open_preview_window", expect.anything());
    fireEvent.keyDown(document.activeElement!, { key: " ", code: "Space" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("open_preview_window", { request: { entryId: 7, batchId: null, owner: "history", takeFocus: false } }));
  });

  it("late preview completion does not reopen after Escape, and reopening history resets list focus", async () => {
    const base = invokeMock.getMockImplementation()!;
    let finish!: () => void;
    invokeMock.mockImplementation((command: string, args: unknown) => command === "open_preview_window"
      ? new Promise<void>((resolve) => { finish = resolve; }) : base(command, args));
    render(<History />);
    await screen.findByText(entry.description);
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    fireEvent.keyDown(search, { key: "ArrowDown" });
    fireEvent.keyDown(document.activeElement!, { key: " ", code: "Space" });
    await waitFor(() => expect(finish).toBeTypeOf("function"));
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    await act(async () => finish());
    expect(invokeMock.mock.calls.filter(([command]) => command === "open_preview_window")).toHaveLength(1);
    fireEvent.keyDown(document.activeElement!, { key: "Escape" });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("close_history_window"));
    await act(async () => historyListeners.get("tailsync://history-open")?.({ payload: {} }));
    expect(document.querySelector(".history-list")).toHaveFocus();
    fireEvent.keyDown(search, { key: "ArrowDown" });
    expect(document.querySelector(".history-list")).toHaveFocus();
  });

  it("a restore in the other WebView blocks keyboard and entry restore until released", async () => {
    render(<History />);
    await screen.findByText(entry.description);
    const search = screen.getByPlaceholderText("history.searchPlaceholder");
    act(() => search.focus());
    await waitFor(() => expect(document.querySelector(".app")).toHaveAttribute("data-focused-entry-id", String(entry.id)));
    await act(async () => historyListeners.get("tailsync://restore-state")?.({ payload: { active: true, epoch: 1 } }));
    fireEvent.keyDown(search, { key: "Enter" });
    fireEvent.doubleClick(screen.getByText(entry.description).closest(".history-item")!);
    fireEvent.keyDown(search, { key: "ArrowDown" });
    expect(invokeMock.mock.calls.some(([command]) => command === "restore_entry")).toBe(false);
    expect(search).toHaveFocus();
    await act(async () => historyListeners.get("tailsync://restore-state")?.({ payload: { active: false, epoch: 1 } }));
    fireEvent.keyDown(search, { key: "Enter", ctrlKey: true });
    await waitFor(() => expect(invokeMock).toHaveBeenCalledWith("restore_entry", { id: entry.id }));
  });

  it("replaces demo rows on cross-window completion without sending virtual IDs to restore", async () => {
    vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
    const key = "tailsync-guided-tour-v2";
    localStorage.setItem(key, JSON.stringify({ active: true, index: 4 }));
    render(<History />);
    const demo = await screen.findByText("演示 · 欢迎使用 TailSync / Welcome");
    // Settle capability reads before simulating a later event from Settings.
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 50)); });
    await act(async () => {
      localStorage.setItem(key, JSON.stringify({ active: false, index: 14 }));
      window.dispatchEvent(new StorageEvent("storage", { key }));
    });
    await screen.findByText(entry.description);
    expect(screen.queryByText("演示 · 欢迎使用 TailSync / Welcome")).toBeNull();
    fireEvent.doubleClick(demo.closest(".history-item")!);
    expect(invokeMock.mock.calls.some(([command, args]) => command === "restore_entry" && (args as {id: number}).id >= 8_000_000_000)).toBe(false);
    expect(invokeMock.mock.calls.some(([command, args]) => command === "get_image_data" && (args as {id: number}).id >= 8_000_000_000)).toBe(false);
    vi.unstubAllGlobals();
  });

  it("blocks stale demo row actions even before the cross-window notification arrives", async () => {
    vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
    const key = "tailsync-guided-tour-v2";
    localStorage.setItem(key, JSON.stringify({ active: true, index: 4 }));
    render(<History />);
    await screen.findByText("演示 · 欢迎使用 TailSync / Welcome");
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 50)); });
    const row = screen.getByText("演示 · 欢迎使用 TailSync / Welcome").closest(".history-item")!;
    localStorage.setItem(key, JSON.stringify({ active: false, index: 14 }));
    fireEvent.doubleClick(row);
    fireEvent.contextMenu(row);
    expect(invokeMock.mock.calls.some(([command]) => command === "restore_entry" || command === "delete_entry")).toBe(false);
    vi.unstubAllGlobals();
  });

});

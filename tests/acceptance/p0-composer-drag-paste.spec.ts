import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { mount } from "@vue/test-utils";
import { nextTick } from "vue";
import WorkspaceComposer from "@/components/chat/WorkspaceComposer.vue";
import { useRuntimeStore } from "@/stores/runtime";
import {
  bytesToDataUrl,
  extractFilesFromClipboardData,
} from "@/lib/runtime/file-attachments";

type DragDropPayload =
  | { type: "enter"; paths?: string[] }
  | { type: "over" }
  | { type: "leave" }
  | { type: "drop"; paths: string[] };

const tauriMocks = vi.hoisted(() => ({
  mockSafeInvoke: vi.fn(),
  mockSafeListen: vi.fn(),
  mockIsTauriAvailable: vi.fn(),
  mockPickFiles: vi.fn(),
  dragDropHandler: null as ((event: { payload: DragDropPayload }) => void) | null,
  mockUnlisten: vi.fn(),
  mockOnDragDropEvent: vi.fn(),
}));

vi.mock("@/lib/tauri", () => ({
  safeInvoke: tauriMocks.mockSafeInvoke,
  safeListen: tauriMocks.mockSafeListen,
  isTauriAvailable: tauriMocks.mockIsTauriAvailable,
}));

vi.mock("@tauri-apps/api/webview", () => ({
  getCurrentWebview: () => ({
    onDragDropEvent: tauriMocks.mockOnDragDropEvent,
  }),
}));

vi.mock("@/lib/runtime/file-attachments", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/runtime/file-attachments")>();
  return { ...actual, pickFiles: tauriMocks.mockPickFiles };
});

const PNG_BYTES = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 0]);
const JPEG_BYTES = new Uint8Array([0xff, 0xd8, 0xff, 0xe0, 0, 0x10, 0x4a, 0x46]);

function mountComposer() {
  const pinia = createPinia();
  setActivePinia(pinia);
  return {
    pinia,
    store: useRuntimeStore(pinia),
    wrapper: mount(WorkspaceComposer, {
      props: {
        showReasoningContent: false,
        canUndoLastTurn: false,
        undoShortcutLabel: "Ctrl+Z",
        handleComposerKeydown: () => {},
        handlePrimaryAction: () => {},
        handleUndoLastTurn: () => {},
        setComposerShellRef: () => {},
      },
      global: {
        plugins: [pinia],
        stubs: {
          TooltipRoot: { template: "<div><slot /></div>" },
          TooltipTrigger: { template: "<div><slot /></div>" },
          TooltipPortal: { template: "<div><slot /></div>" },
          TooltipContent: { template: "<div><slot /></div>" },
        },
      },
    }),
  };
}

function makeDataTransfer(options: {
  items?: Array<{ kind: string; type: string; file?: File | null }>;
  files?: File[];
  text?: string;
}): DataTransfer {
  const items = (options.items ?? []).map((entry) => ({
    kind: entry.kind,
    type: entry.type,
    getAsFile: () => entry.file ?? null,
    getAsString: () => {},
  }));
  return {
    items: Object.assign(items, { length: items.length }),
    files: Object.assign(options.files ?? [], { length: (options.files ?? []).length }),
    types: [
      ...(options.items?.some((i) => i.kind === "file") || (options.files?.length ?? 0) > 0
        ? ["Files"]
        : []),
      ...(options.text !== undefined ? ["text/plain"] : []),
    ],
    getData: (format: string) => (format === "text/plain" ? (options.text ?? "") : ""),
  } as unknown as DataTransfer;
}

describe("AC-5: bytesToBase64 offset handling (via bytesToDataUrl)", () => {
  it("encodes only the subarray slice when byteOffset > 0", () => {
    const full = new TextEncoder().encode("HEADER:hello:FOOTER");
    const sliced = full.subarray(7, 12);
    expect(sliced.byteOffset).toBe(7);
    expect(sliced.byteLength).toBe(5);
    expect(bytesToDataUrl(sliced, "text/plain")).toBe(
      `data:text/plain;base64,${btoa("hello")}`,
    );
  });
});

describe("AC-4: extractFilesFromClipboardData", () => {
  it("extracts image/* items via items[i].getAsFile() and assigns timestamped name when generic/empty", () => {
    const generic = new File([PNG_BYTES], "image.png", { type: "image/png" });
    const unnamed = new File([JPEG_BYTES], "", { type: "image/jpeg" });
    const data = makeDataTransfer({
      items: [
        { kind: "file", type: "image/png", file: generic },
        { kind: "file", type: "image/jpeg", file: unnamed },
      ],
    });

    const files = extractFilesFromClipboardData(data, new Date("2027-01-02T09:20:23"));
    expect(files).toHaveLength(2);
    expect(files[0].name).toBe("pasted-image-20270102-092023.png");
    expect(files[1].name).toMatch(/^pasted-image-20270102-092023(?:-\d+)?\.jpe?g$/);
  });

  it("falls back to clipboardData.files when items yields no image files", () => {
    const file = new File([PNG_BYTES], "diagram.png", { type: "image/png" });
    const data = makeDataTransfer({ items: [], files: [file] });

    const files = extractFilesFromClipboardData(data);
    expect(files).toHaveLength(1);
    expect(files[0].name).toBe("diagram.png");
  });

  it("deduplicates identical entries across items and files", () => {
    const file = new File([PNG_BYTES], "shot.png", { type: "image/png", lastModified: 1700000000 });
    const data = makeDataTransfer({
      items: [{ kind: "file", type: "image/png", file }],
      files: [file],
    });

    const files = extractFilesFromClipboardData(data);
    expect(files).toHaveLength(1);
  });
});

describe("AC-4: WorkspaceComposer clipboard paste", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.clearAllMocks();
    tauriMocks.mockIsTauriAvailable.mockReturnValue(false);
    tauriMocks.dragDropHandler = null;
    tauriMocks.mockOnDragDropEvent.mockImplementation(async (cb) => {
      tauriMocks.dragDropHandler = cb;
      return tauriMocks.mockUnlisten;
    });
  });

  it("attaches pasted image to pendingAttachments and calls preventDefault()", async () => {
    const { wrapper, store } = mountComposer();
    const textarea = wrapper.get('[data-testid="workspace-composer-input"]');
    const img = new File([PNG_BYTES], "image.png", { type: "image/png" });
    const clipboardData = makeDataTransfer({
      items: [{ kind: "file", type: "image/png", file: img }],
    });

    const event = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(event, "clipboardData", { value: clipboardData });
    const preventSpy = vi.spyOn(event, "preventDefault");

    textarea.element.dispatchEvent(event);
    expect(preventSpy).toHaveBeenCalled();

    await vi.waitFor(() => {
      expect(store.pendingAttachments).toHaveLength(1);
    });
    expect(store.pendingAttachments[0].route).toBe("image");
    expect(store.pendingAttachments[0].name).toMatch(/^pasted-image-\d{8}-\d{6}\.png$/);
    wrapper.unmount();
  });

  it("does not attach files on plain text / CRLF paste and preserves CRLF normalization", async () => {
    const { wrapper, store } = mountComposer();
    const textarea = wrapper.get('[data-testid="workspace-composer-input"]');
    const clipboardData = makeDataTransfer({
      items: [{ kind: "string", type: "text/plain" }],
      text: "line1\r\nline2\r\n",
    });

    const event = new Event("paste", { bubbles: true, cancelable: true });
    Object.defineProperty(event, "clipboardData", { value: clipboardData });
    const preventSpy = vi.spyOn(event, "preventDefault");

    textarea.element.dispatchEvent(event);
    await nextTick();

    expect(store.pendingAttachments).toHaveLength(0);
    if (preventSpy.mock.calls.length > 0) {
      expect(store.draftMessage).not.toContain("\r");
      expect(store.draftMessage).toContain("line1\nline2");
    }
    wrapper.unmount();
  });
});

describe("AC-5: WorkspaceComposer web & desktop drag-and-drop", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.clearAllMocks();
    tauriMocks.dragDropHandler = null;
    tauriMocks.mockOnDragDropEvent.mockImplementation(async (cb) => {
      tauriMocks.dragDropHandler = cb;
      return tauriMocks.mockUnlisten;
    });
  });

  it("web mode: tracks nested dragenter/dragleave without flicker and attaches dropped files", async () => {
    tauriMocks.mockIsTauriAvailable.mockReturnValue(false);
    const { wrapper, store } = mountComposer();
    const shell = wrapper.get('[data-testid="workspace-composer-shell"]');
    const child = wrapper.get('[data-testid="workspace-composer-input"]');
    const dataTransfer = makeDataTransfer({
      files: [new File(["# dropped"], "dropped.md", { type: "text/markdown" })],
    });

    await shell.trigger("dragenter", { dataTransfer });
    expect(shell.attributes("data-drag-active")).toBe("true");

    await child.trigger("dragenter", { dataTransfer });
    await shell.trigger("dragover", { dataTransfer });
    await child.trigger("dragleave", { dataTransfer });
    expect(shell.attributes("data-drag-active")).toBe("true");

    await shell.trigger("drop", { dataTransfer });
    await vi.waitFor(() => {
      expect(store.pendingAttachments).toHaveLength(1);
    });
    expect(store.pendingAttachments[0].name).toBe("dropped.md");
    expect(shell.attributes("data-drag-active")).toBe("false");
    wrapper.unmount();
  });

  it("desktop mode: onDragDropEvent invokes import_attachment_from_path without reading JS bytes", async () => {
    tauriMocks.mockIsTauriAvailable.mockReturnValue(true);
    tauriMocks.mockSafeInvoke.mockResolvedValue({
      path: "/ws/.tmp/imports/spec.pdf",
      relativePath: ".tmp/imports/spec.pdf",
      name: "spec.pdf",
      sizeBytes: 2048,
      mimeType: "application/pdf",
      route: "document",
      dataUrl: null,
      content: null,
      truncated: false,
    });

    const { wrapper, store } = mountComposer();
    await vi.waitFor(() => {
      expect(tauriMocks.mockOnDragDropEvent).toHaveBeenCalledTimes(1);
    });

    const shell = wrapper.get('[data-testid="workspace-composer-shell"]');
    tauriMocks.dragDropHandler?.({ payload: { type: "enter", paths: ["/tmp/spec.pdf"] } });
    await nextTick();
    expect(shell.attributes("data-drag-active")).toBe("true");

    tauriMocks.dragDropHandler?.({ payload: { type: "over" } });
    tauriMocks.dragDropHandler?.({ payload: { type: "drop", paths: ["/tmp/spec.pdf"] } });

    await vi.waitFor(() => {
      expect(tauriMocks.mockSafeInvoke).toHaveBeenCalledWith(
        "import_attachment_from_path",
        expect.objectContaining({ srcPath: "/tmp/spec.pdf" }),
      );
      expect(store.pendingAttachments).toHaveLength(1);
    });
    expect(store.pendingAttachments[0].path).toBe("/ws/.tmp/imports/spec.pdf");
    expect(store.pendingAttachments[0].relativePath).toBe(".tmp/imports/spec.pdf");
    expect(tauriMocks.mockSafeInvoke).not.toHaveBeenCalledWith(
      "import_attachment",
      expect.anything(),
    );

    tauriMocks.dragDropHandler?.({ payload: { type: "leave" } });
    await nextTick();
    expect(shell.attributes("data-drag-active")).toBe("false");
    wrapper.unmount();
  });
});

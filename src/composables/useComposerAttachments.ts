import { onBeforeUnmount, onMounted, ref } from "vue";
import { isTauriAvailable } from "@/lib/tauri";
import {
  extractFilesFromClipboardData,
  extractFilesFromDataTransfer
} from "@/lib/runtime/file-attachments";

export type ComposerAttachmentsOptions = {
  addFiles: (files: File[]) => Promise<{ added: number; errors: string[] }>;
  addPaths: (paths: string[]) => Promise<{ added: number; errors: string[] }>;
  onErrors?: (errors: string[]) => void;
  disabled?: () => boolean;
};

function hasFilesInDataTransfer(dataTransfer: DataTransfer | null | undefined): boolean {
  if (!dataTransfer) return false;
  if (dataTransfer.types && Array.from(dataTransfer.types).includes("Files")) return true;
  return Boolean(dataTransfer.files && dataTransfer.files.length > 0);
}

/**
 * 统一管理输入框的拖拽（HTML5 Web + Tauri v2 原生路径事件）与剪贴板图片粘贴。
 */
export function useComposerAttachments(options: ComposerAttachmentsOptions) {
  const isDragOver = ref(false);
  let dragDepth = 0;
  let unlistenNativeDrop: (() => void) | null = null;
  let disposed = false;

  function resetDragState() {
    dragDepth = 0;
    isDragOver.value = false;
  }

  function isDisabled(): boolean {
    return Boolean(options.disabled?.());
  }

  function reportResult(result: { errors: string[] }) {
    if (result.errors.length > 0) options.onErrors?.(result.errors);
  }

  function onDragEnter(event: DragEvent) {
    if (isDisabled() || !hasFilesInDataTransfer(event.dataTransfer)) return;
    event.preventDefault();
    dragDepth += 1;
    isDragOver.value = true;
  }

  function onDragOver(event: DragEvent) {
    if (isDisabled() || !hasFilesInDataTransfer(event.dataTransfer)) return;
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = "copy";
    isDragOver.value = true;
  }

  function onDragLeave(event: DragEvent) {
    if (isDisabled() || !hasFilesInDataTransfer(event.dataTransfer)) return;
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) isDragOver.value = false;
  }

  async function onDrop(event: DragEvent) {
    if (!hasFilesInDataTransfer(event.dataTransfer)) return;
    event.preventDefault();
    resetDragState();
    if (isDisabled() || isTauriAvailable()) return;
    const files = extractFilesFromDataTransfer(event.dataTransfer);
    if (files.length === 0) return;
    try {
      reportResult(await options.addFiles(files));
    } catch (error) {
      options.onErrors?.([String(error)]);
    }
  }

  function handlePasteImages(event: ClipboardEvent): boolean {
    if (isDisabled()) return false;
    const images = extractFilesFromClipboardData(event.clipboardData);
    if (images.length === 0) return false;
    event.preventDefault();
    void options
      .addFiles(images)
      .then(reportResult)
      .catch((error) => options.onErrors?.([String(error)]));
    return true;
  }

  onMounted(async () => {
    if (!isTauriAvailable()) return;
    try {
      const { getCurrentWebview } = await import("@tauri-apps/api/webview");
      const unlisten = await getCurrentWebview().onDragDropEvent((event) => {
        const payload = event.payload;
        if (payload.type === "enter" || payload.type === "over") {
          if (!isDisabled()) isDragOver.value = true;
          return;
        }
        if (payload.type === "leave") {
          resetDragState();
          return;
        }
        if (payload.type === "drop") {
          resetDragState();
          if (isDisabled() || !payload.paths?.length) return;
          void options
            .addPaths(payload.paths)
            .then(reportResult)
            .catch((error) => options.onErrors?.([String(error)]));
        }
      });
      if (disposed) unlisten();
      else unlistenNativeDrop = unlisten;
    } catch (error) {
      console.warn("[composer] 注册原生拖拽监听失败，已回退 HTML5 模式:", error);
    }
  });

  onBeforeUnmount(() => {
    disposed = true;
    if (unlistenNativeDrop) {
      unlistenNativeDrop();
      unlistenNativeDrop = null;
    }
    resetDragState();
  });

  return { isDragOver, onDragEnter, onDragOver, onDragLeave, onDrop, handlePasteImages };
}

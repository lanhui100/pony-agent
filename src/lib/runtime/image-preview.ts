import { isTauriAvailable, safeInvoke } from "@/lib/tauri";
import type { AttachmentMeta } from "@/types/runtime";

export const MAX_IMAGE_PREVIEW_CACHE_ENTRIES = 120;
export const MAX_IMAGE_PREVIEW_CACHE_BYTES = 64 * 1024 * 1024;

// 严格拒绝空白、换行、SVG 及非图片 scheme
const SAFE_IMAGE_DATA_URL_PATTERN =
  /^data:image\/(png|jpeg|jpg|webp|gif);base64,[A-Za-z0-9+/=]+$/i;

const IMAGE_EXTENSION_PATTERN = /\.(png|jpe?g|webp|gif)$/i;

const previewCache = new Map<string, string>();
let previewCacheBytes = 0;
const inflightLoads = new Map<string, Promise<string | null>>();

export function isSafeImageDataUrl(value: unknown): value is string {
  return typeof value === "string" && SAFE_IMAGE_DATA_URL_PATTERN.test(value.trim());
}

export function isImageAttachment(attachment: AttachmentMeta | null | undefined): boolean {
  if (!attachment) return false;
  const mime = (attachment.mimeType ?? "").trim().toLowerCase();
  if (mime.startsWith("image/")) {
    return true;
  }
  const name = (attachment.name ?? "").trim();
  const rel = (attachment.relativePath ?? "").trim();
  return IMAGE_EXTENSION_PATTERN.test(name) || IMAGE_EXTENSION_PATTERN.test(rel);
}

export function attachmentPreviewKey(attachment: AttachmentMeta): string {
  const assetId = attachment.assetId?.trim();
  if (assetId) return `asset:${assetId}`;
  const relativePath = attachment.relativePath?.trim();
  if (relativePath) return `path:${relativePath}`;
  return `id:${attachment.id}`;
}

/**
 * 仅使用具有唯一性的键（assetId / relativePath / id），绝不使用裸文件名 `name:`，
 * 避免不同轮次或不同会话上传同名图片（如 screenshot.png）时发生跨图串读。
 */
function uniqueCacheKeys(keys: {
  id?: string | null;
  assetId?: string | null;
  relativePath?: string | null;
}): string[] {
  const out: string[] = [];
  const assetId = keys.assetId?.trim();
  if (assetId) out.push(`asset:${assetId}`);
  const relativePath = keys.relativePath?.trim();
  if (relativePath) out.push(`path:${relativePath}`);
  const id = keys.id?.trim();
  if (id) out.push(`id:${id}`);
  return out;
}

function evictEntry(key: string) {
  const existing = previewCache.get(key);
  if (existing !== undefined) {
    previewCache.delete(key);
    previewCacheBytes = Math.max(0, previewCacheBytes - existing.length);
  }
}

function touchCache(key: string, dataUrl: string) {
  evictEntry(key);
  if (dataUrl.length > MAX_IMAGE_PREVIEW_CACHE_BYTES) {
    return;
  }
  previewCache.set(key, dataUrl);
  previewCacheBytes += dataUrl.length;
  while (
    previewCache.size > MAX_IMAGE_PREVIEW_CACHE_ENTRIES ||
    previewCacheBytes > MAX_IMAGE_PREVIEW_CACHE_BYTES
  ) {
    const oldestKey = previewCache.keys().next().value;
    if (oldestKey === undefined) break;
    evictEntry(oldestKey);
  }
}

export function rememberAttachmentImagePreview(
  keys: {
    id?: string | null;
    assetId?: string | null;
    relativePath?: string | null;
  },
  dataUrl: string
): void {
  if (!isSafeImageDataUrl(dataUrl)) return;
  const trimmed = dataUrl.trim();
  for (const key of uniqueCacheKeys(keys)) {
    touchCache(key, trimmed);
  }
}

export function getCachedAttachmentImagePreview(attachment: AttachmentMeta): string | null {
  for (const key of uniqueCacheKeys(attachment)) {
    const hit = previewCache.get(key);
    if (hit) {
      touchCache(key, hit);
      return hit;
    }
  }
  return null;
}

export async function resolveAttachmentImagePreview(
  attachment: AttachmentMeta,
  sessionId?: string | null
): Promise<string | null> {
  const cached = getCachedAttachmentImagePreview(attachment);
  if (cached) {
    return cached;
  }

  const relativePath = attachment.relativePath?.trim() || null;
  const assetId = attachment.assetId?.trim() || null;
  if (!relativePath && !assetId) {
    return null;
  }

  if (!isTauriAvailable()) {
    return null;
  }

  const dedupeKey = `${sessionId?.trim() || ""}|${attachmentPreviewKey(attachment)}`;
  const existing = inflightLoads.get(dedupeKey);
  if (existing) {
    return existing;
  }

  const promise = safeInvoke<string | null>("load_attachment_image_data_url", {
    sessionId: sessionId?.trim() || null,
    relativePath,
    assetId
  })
    .then((result) => {
      if (isSafeImageDataUrl(result)) {
        const trimmed = result.trim();
        rememberAttachmentImagePreview(attachment, trimmed);
        return trimmed;
      }
      return null;
    })
    .catch(() => null)
    .finally(() => {
      if (inflightLoads.get(dedupeKey) === promise) {
        inflightLoads.delete(dedupeKey);
      }
    });

  inflightLoads.set(dedupeKey, promise);
  return promise;
}

export function clearAttachmentImagePreviewCache(): void {
  previewCache.clear();
  previewCacheBytes = 0;
  inflightLoads.clear();
}

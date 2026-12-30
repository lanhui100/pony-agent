import { beforeEach, describe, expect, it, vi } from "vitest";
import { mount, flushPromises } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import WorkspaceTurnItem, { type TurnBucket } from "@/components/chat/WorkspaceTurnItem.vue";
import {
  clearAttachmentImagePreviewCache,
  getCachedAttachmentImagePreview,
  isImageAttachment,
  isSafeImageDataUrl,
  rememberAttachmentImagePreview,
} from "@/lib/runtime/image-preview";

const TINY_PNG_DATA_URL =
  "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=";
const SECOND_PNG_DATA_URL =
  "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

function mountTurnItem(turn: TurnBucket) {
  return mount(WorkspaceTurnItem, {
    props: {
      turn,
      events: [],
      shouldShowAgentArticle: false,
      rollbackInFlight: false,
      confirmRollback: vi.fn(),
      setUserMessageRef: vi.fn(),
      setAgentMessageRef: vi.fn(),
      handleMarkdownRenderComplete: vi.fn(),
      shouldUseMarkdownAssistantRendering: () => false,
      shouldUseOptimizedAssistantStreaming: () => false,
      streamingReasoningStable: (r) => r,
      streamingReasoningFade: () => "",
      assistantDisplayedReasoningFadeStyle: () => undefined,
      assistantDisplayedReasoningFadeKey: () => 0,
    },
    global: {
      stubs: {
        Teleport: true,
      },
    },
  });
}

describe("Message stream image rendering (Point 3)", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    clearAttachmentImagePreviewCache();
  });

  it("strictly validates image data URLs (rejects whitespace, newlines, SVG, empty base64, remote URLs)", () => {
    expect(isSafeImageDataUrl(TINY_PNG_DATA_URL)).toBe(true);
    expect(isSafeImageDataUrl("data:image/png;base64,")).toBe(false);
    expect(isSafeImageDataUrl("data:image/png;base64,   \n  ")).toBe(false);
    expect(isSafeImageDataUrl("data:image/png;base64,AAAA\nBBBB")).toBe(false);
    expect(isSafeImageDataUrl("data:image/svg+xml;base64,PHN2Zy8+")).toBe(false);
    expect(isSafeImageDataUrl("data:text/html;base64,PHNjcmlwdD4=")).toBe(false);
    expect(isSafeImageDataUrl("https://evil.example/tracker.png")).toBe(false);
    expect(isSafeImageDataUrl("javascript:alert(1)")).toBe(false);

    expect(isImageAttachment({ id: "1", mimeType: "image/png", name: "a.png" })).toBe(true);
    expect(isImageAttachment({ id: "2", mimeType: "application/pdf", name: "doc.pdf" })).toBe(false);
  });

  it("never collides across turns or sessions for identically named images (e.g. screenshot.png)", () => {
    rememberAttachmentImagePreview(
      { id: "att-turn-1", relativePath: "session-a/att-1.dataurl" },
      TINY_PNG_DATA_URL
    );
    rememberAttachmentImagePreview(
      { id: "att-turn-2", relativePath: "session-b/att-2.dataurl" },
      SECOND_PNG_DATA_URL
    );

    // 新轮次/新会话同名图片 screenshot.png 不应错误命中旧缓存
    expect(
      getCachedAttachmentImagePreview({
        id: "att-turn-3",
        name: "screenshot.png",
        mimeType: "image/png",
        relativePath: "session-c/att-3.dataurl",
      })
    ).toBeNull();

    // 各自按唯一 id/relativePath 命中正确图片
    expect(
      getCachedAttachmentImagePreview({
        id: "att-turn-1",
        name: "screenshot.png",
        mimeType: "image/png",
        relativePath: "session-a/att-1.dataurl",
      })
    ).toBe(TINY_PNG_DATA_URL);
    expect(
      getCachedAttachmentImagePreview({
        id: "att-turn-2",
        name: "screenshot.png",
        mimeType: "image/png",
        relativePath: "session-b/att-2.dataurl",
      })
    ).toBe(SECOND_PNG_DATA_URL);
  });

  it("renders user attached image thumbnails, closes lightbox on Escape without leaking to window listeners, and falls back on img error", async () => {
    rememberAttachmentImagePreview(
      { id: "pending-1-1", relativePath: ".tmp/imports/diag.png" },
      TINY_PNG_DATA_URL
    );

    const turn: TurnBucket = {
      turnId: "turn-img-1",
      user: {
        id: "user-1",
        turnId: "turn-img-1",
        role: "user",
        content: "看看这张截图\n\n[已附图片 1 张：diag.png]",
        attachments: [
          {
            id: "pending-1-1",
            name: "diag.png",
            mimeType: "image/png",
            relativePath: ".tmp/imports/diag.png",
            sizeBytes: 128,
            createdAtMs: Date.now(),
          },
          {
            id: "doc-1",
            name: "notes.txt",
            mimeType: "text/plain",
            relativePath: ".tmp/imports/notes.txt",
            sizeBytes: 64,
            createdAtMs: Date.now(),
          },
        ],
        status: "done",
        tokenCount: null,
      },
      assistant: null,
      tools: [],
      mergedTools: [],
      systemNotices: [],
    };

    const wrapper = mountTurnItem(turn);
    await flushPromises();

    const gallery = wrapper.find('[data-testid="workspace-user-image-gallery"]');
    expect(gallery.exists()).toBe(true);
    const thumbs = wrapper.findAll('[data-testid="workspace-user-image-thumb"]');
    expect(thumbs).toHaveLength(1);
    expect(thumbs[0].find("img").attributes("src")).toBe(TINY_PNG_DATA_URL);

    // Click opens lightbox
    await thumbs[0].trigger("click");
    expect(wrapper.find('[data-testid="workspace-image-lightbox"]').exists()).toBe(true);

    // Escape closes lightbox AND stops propagation before bubbling window listeners (e.g. HomeWorkspace double-Esc stop)
    const parentEscSpy = vi.fn();
    window.addEventListener("keydown", parentEscSpy);
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "Escape", cancelable: true }));
    await flushPromises();
    window.removeEventListener("keydown", parentEscSpy);

    expect(wrapper.find('[data-testid="workspace-image-lightbox"]').exists()).toBe(false);
    expect(parentEscSpy).not.toHaveBeenCalled();

    // Image decode @error gracefully degrades to fallback chip
    await thumbs[0].find("img").trigger("error");
    await flushPromises();
    expect(wrapper.find('[data-testid="workspace-user-image-thumb"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="workspace-user-image-fallback"]').exists()).toBe(true);

    wrapper.unmount();
  });

  it("renders graceful fallback chip when image attachment cannot be loaded", async () => {
    const turn: TurnBucket = {
      turnId: "turn-img-missing",
      user: {
        id: "user-2",
        turnId: "turn-img-missing",
        role: "user",
        content: "[已附图片 1 张：expired.png]",
        attachments: [
          {
            id: "att-expired",
            name: "expired.png",
            mimeType: "image/png",
            relativePath: "s1/att-expired.dataurl",
            sizeBytes: 128,
            createdAtMs: Date.now(),
          },
        ],
        status: "done",
        tokenCount: null,
      },
      assistant: null,
      tools: [],
      mergedTools: [],
      systemNotices: [],
    };

    const wrapper = mountTurnItem(turn);
    await flushPromises();

    expect(wrapper.find('[data-testid="workspace-user-image-thumb"]').exists()).toBe(false);
    const fallback = wrapper.find('[data-testid="workspace-user-image-fallback"]');
    expect(fallback.exists()).toBe(true);
    expect(fallback.text()).toContain("expired.png");
    wrapper.unmount();
  });
});

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import WindowControls from "@/components/WindowControls.vue";

const mockIsMaximized = vi.fn<() => Promise<boolean>>();
const mockToggleMaximize = vi.fn<() => Promise<void>>();
const mockMinimize = vi.fn<() => Promise<void>>();
const mockClose = vi.fn<() => Promise<void>>();
const mockUnlisten = vi.fn();
let resizeCallback: (() => void) | null = null;

vi.mock("@/lib/tauri", () => ({
  isTauriAvailable: () => true,
}));

vi.mock("@/lib/webTransport", () => ({
  isWebBackendAvailable: () => false,
}));

vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    isMaximized: mockIsMaximized,
    toggleMaximize: mockToggleMaximize,
    minimize: mockMinimize,
    close: mockClose,
    onResized: vi.fn(async (cb: () => void) => {
      resizeCallback = cb;
      return mockUnlisten;
    }),
  }),
}));

describe("WindowControls.vue", () => {
  beforeEach(() => {
    resizeCallback = null;
    mockIsMaximized.mockReset().mockResolvedValue(false);
    mockToggleMaximize.mockReset().mockResolvedValue(undefined);
    mockMinimize.mockReset().mockResolvedValue(undefined);
    mockClose.mockReset().mockResolvedValue(undefined);
    mockUnlisten.mockReset();
  });

  afterEach(() => {
    vi.clearAllMocks();
  });

  it("syncs maximized/restore label on toggle and resize, and cleans up listener on unmount", async () => {
    const wrapper = mount(WindowControls);
    await flushPromises();

    const buttons = wrapper.findAll("button");
    expect(buttons).toHaveLength(3);
    expect(buttons[0].attributes("title")).toBe("最小化");
    expect(buttons[2].attributes("title")).toBe("关闭");

    await buttons[0].trigger("click");
    await flushPromises();
    expect(mockMinimize).toHaveBeenCalledTimes(1);

    await buttons[2].trigger("click");
    await flushPromises();
    expect(mockClose).toHaveBeenCalledTimes(1);

    const maxBtn = wrapper.get('[data-testid="window-control-maximize"]');
    expect(maxBtn.attributes("aria-label")).toBe("最大化");

    mockIsMaximized.mockResolvedValueOnce(true);
    await maxBtn.trigger("click");
    await flushPromises();
    expect(mockToggleMaximize).toHaveBeenCalledTimes(1);
    expect(maxBtn.attributes("aria-label")).toBe("还原");

    mockIsMaximized.mockResolvedValueOnce(false);
    resizeCallback?.();
    await flushPromises();
    expect(maxBtn.attributes("aria-label")).toBe("最大化");

    wrapper.unmount();
    expect(mockUnlisten).toHaveBeenCalledTimes(1);
  });
});

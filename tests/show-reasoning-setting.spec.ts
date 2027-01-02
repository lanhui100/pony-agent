import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { enableAutoUnmount, flushPromises, mount } from "@vue/test-utils";
import ConfigGeneralSection from "@/components/config/ConfigGeneralSection.vue";
import { SHOW_REASONING_STORAGE_KEY, useSettingsStore } from "@/stores/settings";

const tauriMocks = vi.hoisted(() => ({
  mockSafeInvoke: vi.fn(),
  mockSafeListen: vi.fn(),
  mockIsTauriAvailable: vi.fn()
}));

vi.mock("@/lib/tauri", () => ({
  safeInvoke: tauriMocks.mockSafeInvoke,
  safeListen: tauriMocks.mockSafeListen,
  isTauriAvailable: tauriMocks.mockIsTauriAvailable
}));

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" }
  });
}

describe("桌面端设置项：显示思考过程开关", () => {
  enableAutoUnmount(afterEach);

  beforeEach(() => {
    vi.clearAllMocks();
    window.localStorage.clear();
    setActivePinia(createPinia());
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => jsonResponse({ tag_name: "v0.0.1", name: null }))
    );
    tauriMocks.mockSafeListen.mockResolvedValue(() => {});
    tauriMocks.mockIsTauriAvailable.mockReturnValue(true);
    tauriMocks.mockSafeInvoke.mockResolvedValue("");
    vi.spyOn(console, "info").mockImplementation(() => {});
    vi.spyOn(console, "warn").mockImplementation(() => {});
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("默认关闭（aria-checked=false），展示「显示思考过程」标签与说明", () => {
    const wrapper = mount(ConfigGeneralSection);

    const section = wrapper.get('[data-testid="config-show-reasoning-section"]');
    expect(section.text()).toContain("显示思考过程");
    const toggle = wrapper.get('[data-testid="config-show-reasoning-switch"]');
    expect(toggle.attributes("aria-checked")).toBe("false");
    expect(toggle.attributes("aria-label")).toBe("显示思考过程");
    expect(useSettingsStore().effectiveShowReasoningContent).toBe(false);
  });

  it("开启开关后调用 save_app_settings 持久化 showReasoningContent=true 并同步 localStorage", async () => {
    tauriMocks.mockSafeInvoke.mockImplementation(async (command: string, args?: unknown) => {
      if (command === "save_app_settings") {
        const payload = args as { settings?: unknown } | undefined;
        return payload?.settings ?? "";
      }
      return "";
    });

    const wrapper = mount(ConfigGeneralSection);
    const toggle = wrapper.get('[data-testid="config-show-reasoning-switch"]');

    await toggle.trigger("click");
    await flushPromises();

    expect(tauriMocks.mockSafeInvoke).toHaveBeenCalledWith(
      "save_app_settings",
      expect.objectContaining({
        settings: expect.objectContaining({ showReasoningContent: true })
      })
    );
    expect(
      wrapper.get('[data-testid="config-show-reasoning-switch"]').attributes("aria-checked")
    ).toBe("true");
    expect(window.localStorage.getItem(SHOW_REASONING_STORAGE_KEY)).toBe("true");
  });

  it("保存失败时回滚开关状态并展示错误提示", async () => {
    tauriMocks.mockSafeInvoke.mockImplementation(async (command: string) => {
      if (command === "save_app_settings") {
        throw new Error("disk full");
      }
      return "";
    });

    const wrapper = mount(ConfigGeneralSection);
    const toggle = wrapper.get('[data-testid="config-show-reasoning-switch"]');

    await toggle.trigger("click");
    await flushPromises();

    expect(
      wrapper.get('[data-testid="config-show-reasoning-switch"]').attributes("aria-checked")
    ).toBe("false");
    expect(useSettingsStore().effectiveShowReasoningContent).toBe(false);
    expect(wrapper.get('[data-testid="config-show-reasoning-error"]').text()).toContain("保存失败");
  });

  it("loadSettings 透传 showReasoningContent 并同步 localStorage，旧配置兼容 localStorage 迁移", async () => {
    const store = useSettingsStore();

    tauriMocks.mockSafeInvoke.mockResolvedValueOnce({
      workspaceMode: "coding",
      showReasoningContent: true
    });
    await store.loadSettings();
    expect(store.effectiveShowReasoningContent).toBe(true);
    expect(window.localStorage.getItem(SHOW_REASONING_STORAGE_KEY)).toBe("true");

    // 旧 settings.json 无 showReasoningContent 字段但 localStorage 已开启时保留开启态
    window.localStorage.setItem(SHOW_REASONING_STORAGE_KEY, "true");
    tauriMocks.mockSafeInvoke.mockResolvedValueOnce({
      workspaceMode: "coding"
    });
    await store.loadSettings();
    expect(store.effectiveShowReasoningContent).toBe(true);
  });
});

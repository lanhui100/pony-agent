import { beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";

const safeInvokeMock = vi.fn();
vi.mock("@/lib/tauri", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/tauri")>();
  return {
    ...actual,
    safeInvoke: (...args: unknown[]) => safeInvokeMock(...args)
  };
});

import WorkspaceComposer from "@/components/chat/WorkspaceComposer.vue";
import { useRuntimeStore } from "@/stores/runtime";
import { useAskStore } from "@/stores/ask";
import { TooltipProvider } from "reka-ui";

function mountComposer() {
  return mount(
    {
      components: { WorkspaceComposer, TooltipProvider },
      template: `
        <TooltipProvider>
          <WorkspaceComposer
            :show-reasoning-content="false"
            :can-undo-last-turn="false"
            undo-shortcut-label="Ctrl+Z"
            :handle-composer-keydown="() => {}"
            :handle-primary-action="() => {}"
            :handle-undo-last-turn="() => {}"
            :set-composer-shell-ref="() => {}"
          />
        </TooltipProvider>
      `
    },
    {
      attachTo: document.body
    }
  );
}

describe("WorkspaceComposer permission modes", () => {
  beforeEach(() => {
    safeInvokeMock.mockReset();
    safeInvokeMock.mockResolvedValue(null);
  });

  it("defaults to workspace_write mode and displays 审批", () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const runtimeStore = useRuntimeStore();

    expect(runtimeStore.toolAuthorizationMode).toBe("workspace_write");

    const wrapper = mountComposer();
    const trigger = wrapper.find('[data-testid="workspace-auth-mode-trigger"]');
    expect(trigger.exists()).toBe(true);
    expect(trigger.text()).toContain("审批");
    wrapper.unmount();
  });

  it("can switch to read_only mode directly", async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const runtimeStore = useRuntimeStore();

    const wrapper = mountComposer();
    const trigger = wrapper.find('[data-testid="workspace-auth-mode-trigger"]');
    await trigger.trigger("click");

    const readOnlyItem = document.querySelector('[data-testid="workspace-auth-mode-item-read_only"]');
    expect(readOnlyItem).not.toBeNull();
    expect(readOnlyItem?.textContent).toContain("规划");

    readOnlyItem?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    expect(runtimeStore.toolAuthorizationMode).toBe("read_only");
    wrapper.unmount();
  });

  it("shows confirmation dialog when switching to full_access and updates store upon confirm", async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const runtimeStore = useRuntimeStore();

    const wrapper = mountComposer();
    const trigger = wrapper.find('[data-testid="workspace-auth-mode-trigger"]');
    await trigger.trigger("click");

    const fullAccessItem = document.querySelector('[data-testid="workspace-auth-mode-item-full_access"]');
    expect(fullAccessItem).not.toBeNull();
    expect(fullAccessItem?.textContent).toContain("自动");

    fullAccessItem?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    await wrapper.vm.$nextTick();
    // 尚未确认，状态不应立即变为 full_access
    expect(runtimeStore.toolAuthorizationMode).toBe("workspace_write");

    const confirmBtn = document.querySelector('[data-testid="confirm-full-access-button"]');
    expect(confirmBtn).not.toBeNull();
    expect(document.body.textContent).toContain("确认切换至自动模式（Auto）？");

    confirmBtn?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    await wrapper.vm.$nextTick();
    expect(runtimeStore.toolAuthorizationMode).toBe("full_access");
    wrapper.unmount();
  });

  it("rotates collaboration mode via Shift+Tab shortcut on composer textarea", async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const runtimeStore = useRuntimeStore();

    const wrapper = mountComposer();
    const textarea = wrapper.find('[data-testid="workspace-composer-input"]');
    expect(textarea.exists()).toBe(true);
    expect(runtimeStore.toolAuthorizationMode).toBe("workspace_write");

    // Shift+Tab: workspace_write (审批) -> opens Auto confirmation dialog
    await textarea.trigger("keydown", { key: "Tab", shiftKey: true });
    await wrapper.vm.$nextTick();
    const confirmBtn = document.querySelector('[data-testid="confirm-full-access-button"]');
    expect(confirmBtn).not.toBeNull();
    confirmBtn?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    await wrapper.vm.$nextTick();
    expect(runtimeStore.toolAuthorizationMode).toBe("full_access");

    // Shift+Tab: full_access (自动) -> read_only (规划)
    await textarea.trigger("keydown", { key: "Tab", shiftKey: true });
    await wrapper.vm.$nextTick();
    expect(runtimeStore.toolAuthorizationMode).toBe("read_only");

    // Shift+Tab: read_only (规划) -> workspace_write (审批)
    await textarea.trigger("keydown", { key: "Tab", shiftKey: true });
    await wrapper.vm.$nextTick();
    expect(runtimeStore.toolAuthorizationMode).toBe("workspace_write");
    wrapper.unmount();
  });

  it("hydrates collaboration mode from backend on session switch", async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const runtimeStore = useRuntimeStore();
    runtimeStore.sessionId = "sess-a";

    safeInvokeMock.mockImplementation(async (cmd: string, payload?: { sessionId?: string }) => {
      if (cmd === "collaboration_mode_get" && payload?.sessionId === "sess-a") {
        return { mode: "plan", toolAuthorizationMode: "read_only" };
      }
      if (cmd === "collaboration_mode_get" && payload?.sessionId === "sess-b") {
        return { mode: "auto", toolAuthorizationMode: "full_access" };
      }
      return null;
    });

    const wrapper = mountComposer();
    await flushPromises();
    expect(runtimeStore.toolAuthorizationMode).toBe("read_only");

    runtimeStore.sessionId = "sess-b";
    await flushPromises();
    expect(runtimeStore.toolAuthorizationMode).toBe("full_access");
    wrapper.unmount();
  });

  it("syncs collaboration_mode_set and refreshes askStore when Auto settles pending asks", async () => {
    const pinia = createPinia();
    setActivePinia(pinia);
    const runtimeStore = useRuntimeStore();
    const askStore = useAskStore();
    runtimeStore.sessionId = "sess-auto-settle";
    const refreshSpy = vi.spyOn(askStore, "refresh").mockResolvedValue(undefined);

    safeInvokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "collaboration_mode_get") {
        return { mode: "standard", toolAuthorizationMode: "workspace_write" };
      }
      if (cmd === "collaboration_mode_set") {
        return {
          mode: "auto",
          toolAuthorizationMode: "full_access",
          settledAsks: [{ requestId: "ask-1", runId: "run-1" }]
        };
      }
      return null;
    });

    const wrapper = mountComposer();
    await flushPromises();
    const textarea = wrapper.find('[data-testid="workspace-composer-input"]');
    await textarea.trigger("keydown", { key: "Tab", shiftKey: true });
    await wrapper.vm.$nextTick();

    const confirmBtn = document.querySelector('[data-testid="confirm-full-access-button"]');
    confirmBtn?.dispatchEvent(new MouseEvent("click", { bubbles: true }));
    await flushPromises();

    expect(safeInvokeMock).toHaveBeenCalledWith("collaboration_mode_set", {
      sessionId: "sess-auto-settle",
      mode: "full_access"
    });
    expect(refreshSpy).toHaveBeenCalledWith({ sessionId: "sess-auto-settle" });
    wrapper.unmount();
  });
});

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent, nextTick } from "vue";
import { flushPromises, mount } from "@vue/test-utils";
import HomeSessionSidebar from "@/components/HomeSessionSidebar.vue";
import { useRuntimeStore } from "@/stores/runtime";
import { DEFAULT_WORKSPACE_ID } from "@/lib/runtime/workspace-constants";
import {
  __resetWebTransportForTests,
  exchangeLaunchToken,
} from "@/lib/webTransport";
import { getFrontendRecorderCapabilitySnapshot } from "@/lib/frontend-flight-recorder";

const ScrollAreaStub = defineComponent({
  template: '<div class="scroll-area-stub"><slot /></div>',
});

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(body === undefined ? null : JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("Web mode UI reactivity & observability parity", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    __resetWebTransportForTests();
    delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  });

  afterEach(() => {
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("HomeSessionSidebar reactively reveals desktop workspace/session controls after Web auth completes", async () => {
    const fetchMock = vi.fn().mockImplementation(async (url: string) => {
      if (url === "/v1/auth/exchange") {
        return jsonResponse({
          mode: "memory_token",
          sessionToken: "sess-tok-sidebar",
          expiresInSecs: 3600,
        });
      }
      if (url === "/v1/rpc/workspace_list") {
        return jsonResponse([
          { id: DEFAULT_WORKSPACE_ID, name: "默认工作区", rootPath: "/tmp/default" },
          { id: "ws-web", name: "Web 项目", rootPath: "/tmp/ws-web" },
        ]);
      }
      return jsonResponse({});
    });
    vi.stubGlobal("fetch", fetchMock);

    const runtimeStore = useRuntimeStore();
    runtimeStore.workspaceList = [
      { id: DEFAULT_WORKSPACE_ID, name: "默认工作区" },
      { id: "ws-web", name: "Web 项目" },
    ];
    runtimeStore.sessionList = [
      {
        conversationId: "sess-web-1",
        title: "Web Session 1",
        summary: "Summary",
        turnCount: 1,
        lastReferencedFile: null,
        updatedAtMs: 1000,
        workspaceId: "ws-web",
      },
    ];

    // Mount BEFORE bootstrapWebAuth/exchangeLaunchToken completes (mimics real browser startup)
    const wrapper = mount(HomeSessionSidebar, {
      global: {
        stubs: {
          ScrollArea: ScrollAreaStub,
          TooltipProvider: { template: "<div><slot /></div>" },
          Tooltip: { template: "<div><slot /></div>" },
        },
      },
    });
    await flushPromises();

    // Before auth, add-workspace button is hidden
    expect(wrapper.find('[data-testid="workspace-add-button"]').exists()).toBe(false);

    // Complete Web auth
    await exchangeLaunchToken("launch-tok-sidebar");
    await flushPromises();
    await nextTick();

    // After auth, desktop-equivalent workspace controls MUST appear reactively
    expect(wrapper.find('[data-testid="workspace-add-button"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="workspace-row-new-ws-web"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="workspace-row-menu-ws-web"]').exists()).toBe(true);

    wrapper.unmount();
  });

  it("frontend-flight-recorder distinguishes tauriAvailable (native desktop) from persistenceAvailable (web backend)", async () => {
    const fetchMock = vi.fn().mockImplementation(async (url: string) => {
      if (url === "/v1/auth/exchange") {
        return jsonResponse({
          mode: "memory_token",
          sessionToken: "sess-tok-ffr",
          expiresInSecs: 3600,
        });
      }
      return jsonResponse({});
    });
    vi.stubGlobal("fetch", fetchMock);

    await exchangeLaunchToken("launch-tok-ffr");

    const state = getFrontendRecorderCapabilitySnapshot();
    expect(state.tauriAvailable).toBe(false);
    expect(state.persistenceAvailable).toBe(true);
  });
});

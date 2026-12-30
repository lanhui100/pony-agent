import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent, h, nextTick } from "vue";
import { mount } from "@vue/test-utils";
import { TooltipProvider } from "reka-ui";
import HomeWorkspace from "@/components/HomeWorkspace.vue";
import WorkspaceComposer from "@/components/chat/WorkspaceComposer.vue";
import { useRuntimeStore } from "@/stores/runtime";

const tauriMocks = vi.hoisted(() => ({
  mockSafeInvoke: vi.fn(),
  mockSafeListen: vi.fn(),
  mockIsTauriAvailable: vi.fn(),
}));

vi.mock("@/lib/tauri", () => ({
  safeInvoke: tauriMocks.mockSafeInvoke,
  safeListen: tauriMocks.mockSafeListen,
  isTauriAvailable: tauriMocks.mockIsTauriAvailable,
}));

const ScrollAreaStub = defineComponent({
  template: '<div class="scroll-area-stub"><slot /></div>',
});

function mountHomeWorkspace() {
  return mount(
    defineComponent({
      render() {
        return h(TooltipProvider, null, {
          default: () => h(HomeWorkspace),
        });
      },
    }),
    {
      global: {
        stubs: {
          ScrollArea: ScrollAreaStub,
        },
      },
    },
  );
}

describe("HomeWorkspace 极简过程模式（hideProcess）集成与覆盖", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    window.localStorage.clear();
    tauriMocks.mockIsTauriAvailable.mockReturnValue(false);
    tauriMocks.mockSafeInvoke.mockReset();
    tauriMocks.mockSafeListen.mockReset();
    tauriMocks.mockSafeListen.mockResolvedValue(() => {});
  });

  afterEach(() => {
    window.localStorage.clear();
  });

  it("支持通过工具栏开关与 Ctrl+O 切换 hideProcess、持久化 localStorage 并按 Ask 过滤空正文回合", async () => {
    const runtimeStore = useRuntimeStore();
    runtimeStore.sessionId = "session-minimal-hw";
    runtimeStore.messages = [
      {
        id: "u-1",
        turnId: "turn-1",
        role: "user",
        content: "检查配置",
        status: "done",
        tokenCount: null,
      },
      {
        id: "t-read",
        turnId: "turn-1",
        role: "tool",
        toolName: "read_file",
        canonicalToolName: "Read",
        displayNameZh: "读取文件",
        detail: "Cargo.toml",
        content: "ok",
        status: "done",
        tokenCount: null,
      },
    ];

    const wrapper = mountHomeWorkspace();
    await nextTick();

    // 1) 通过 WorkspaceComposer 触发 @update:hide-process（覆盖 onHideProcessChange + watch(hideProcess)）
    const composer = wrapper.findComponent(WorkspaceComposer);
    expect(composer.exists()).toBe(true);
    composer.vm.$emit("update:hide-process", true);
    await nextTick();

    expect(window.localStorage.getItem("pony-agent.ui.hide-process")).toBe("true");
    // 仅有非 Ask 工具且无 assistant 正文时，极简模式下不渲染 agent article
    expect(wrapper.find("article.workspace-agent-article").exists()).toBe(false);

    // 2) 通过 Ctrl+O 快捷键触发 toggleHideProcessWithNotice（关闭）
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "o", ctrlKey: true, bubbles: true }));
    await nextTick();
    expect(window.localStorage.getItem("pony-agent.ui.hide-process")).toBe("false");
    expect(runtimeStore.sessionNotice).toContain("已关闭极简过程模式");

    // 3) 再按一次 Ctrl+O（重新开启）
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "o", ctrlKey: true, bubbles: true }));
    await nextTick();
    expect(window.localStorage.getItem("pony-agent.ui.hide-process")).toBe("true");
    expect(runtimeStore.sessionNotice).toContain("已开启极简过程模式");

    wrapper.unmount();
  });
});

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

  it("Ctrl+O 极简过程模式下，底部状态栏展示运行中工具的 description 而非仅显示工具映射名", async () => {
    const runtimeStore = useRuntimeStore();
    runtimeStore.sessionId = "session-minimal-status-desc";
    runtimeStore.isSubmitting = true;
    runtimeStore.phase = "calling_tool";
    runtimeStore.activeTurnId = "turn-running-1";
    runtimeStore.activeTurnStartedAtMs = Date.now() - 12_000;
    runtimeStore.toolActivities = [
      {
        id: "call-run-1",
        name: "exec",
        canonicalToolName: "Run",
        displayNameZh: "运行",
        status: "running",
        description: "执行前端状态栏单元测试",
      },
    ];
    runtimeStore.messages = [
      {
        id: "u-run-1",
        turnId: "turn-running-1",
        role: "user",
        content: "跑一下测试",
        status: "done",
        tokenCount: null,
      },
    ];

    const wrapper = mountHomeWorkspace();
    await nextTick();

    // 非极简模式：底部状态栏直接显示工具 description（去除映射名与前缀）
    expect(wrapper.get('[data-testid="agent-runtime-status-label"]').text()).toBe(
      "执行前端状态栏单元测试"
    );

    // 按 Ctrl+O 切入极简过程模式：底部状态栏仍直接显示工具 description
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "o", ctrlKey: true, bubbles: true }));
    await nextTick();
    expect(wrapper.get('[data-testid="agent-runtime-status-label"]').text()).toBe(
      "执行前端状态栏单元测试"
    );

    // 再次 Ctrl+O 退出极简过程模式：继续直接显示工具 description
    window.dispatchEvent(new KeyboardEvent("keydown", { key: "o", ctrlKey: true, bubbles: true }));
    await nextTick();
    expect(wrapper.get('[data-testid="agent-runtime-status-label"]').text()).toBe(
      "执行前端状态栏单元测试"
    );

    wrapper.unmount();
  });
});

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent, h, nextTick } from "vue";
import { mount, type VueWrapper } from "@vue/test-utils";
import { TooltipProvider } from "reka-ui";
import App from "@/App.vue";
import HomeWorkspace from "@/components/HomeWorkspace.vue";
import { useGoalStore } from "@/stores/goal";
import { useJobsStore } from "@/stores/jobs";
import { useProviderStore } from "@/stores/providers";
import { useRuntimeStore } from "@/stores/runtime";
import { useSettingsStore } from "@/stores/settings";
import { useTeamStore } from "@/stores/team";
import { useUpdateStore } from "@/stores/update";

const tauriMocks = vi.hoisted(() => ({
  safeInvoke: vi.fn().mockResolvedValue(null),
  safeListen: vi.fn().mockResolvedValue(() => {}),
  isTauriAvailable: vi.fn().mockReturnValue(false),
}));

vi.mock("@/lib/tauri", () => ({
  isNativeDesktop: () => true,
  safeInvoke: tauriMocks.safeInvoke,
  safeListen: tauriMocks.safeListen,
  isTauriAvailable: tauriMocks.isTauriAvailable,
}));

const HomeSidebarStub = defineComponent({
  template: '<div data-testid="home-sidebar-stub">home-sidebar</div>',
});

const HomeSessionSidebarStub = defineComponent({
  props: {
    currentPage: { type: String, default: "home" },
    forceCollapsed: { type: Boolean, default: false },
  },
  emits: ["navigate"],
  template: '<div data-testid="home-session-sidebar-stub">left</div>',
});

const HomeWorkspaceStub = defineComponent({
  template: '<div data-testid="home-workspace-stub">workspace</div>',
});

const ConfigPageStub = defineComponent({
  props: { tab: { type: String, default: "general" } },
  template: '<div data-testid="config-page-stub">config</div>',
});

const TooltipProviderStub = defineComponent({
  template: '<div><slot /></div>',
});

const ScrollAreaStub = defineComponent({
  setup(_, { slots, expose }) {
    const viewport = document.createElement("div");
    expose({
      viewportEl: viewport,
      scrollToBottom: vi.fn(),
    });
    return () => h("div", { class: "scroll-area-stub" }, slots.default?.());
  },
});

describe("Desktop UI polish (sidebar gating, frosted header, composer scroll clearance)", () => {
  const wrappers: VueWrapper[] = [];
  let resizeCallbacks: Array<() => void> = [];
  const OriginalResizeObserver = globalThis.ResizeObserver;

  beforeEach(() => {
    setActivePinia(createPinia());
    window.localStorage.clear();
    resizeCallbacks = [];
    vi.spyOn(console, "info").mockImplementation(() => {});
    vi.spyOn(console, "warn").mockImplementation(() => {});
    vi.spyOn(console, "error").mockImplementation(() => {});

    if (!navigator.clipboard) {
      Object.defineProperty(navigator, "clipboard", {
        value: { writeText: vi.fn().mockResolvedValue(undefined) },
        configurable: true,
      });
    } else {
      vi.spyOn(navigator.clipboard, "writeText").mockResolvedValue(undefined);
    }

    const providerStore = useProviderStore();
    vi.spyOn(providerStore, "loadRegistry").mockResolvedValue();
    const settingsStore = useSettingsStore();
    vi.spyOn(settingsStore, "loadSettings").mockResolvedValue();
    const runtimeStore = useRuntimeStore();
    vi.spyOn(runtimeStore, "fetchHealth").mockResolvedValue();
    vi.spyOn(runtimeStore, "fetchAvailableTools").mockResolvedValue();
    vi.spyOn(runtimeStore, "initializeTurnEvents").mockResolvedValue();
    vi.spyOn(runtimeStore, "initializeSessions").mockResolvedValue();
    const updateStore = useUpdateStore();
    vi.spyOn(updateStore, "initialize").mockResolvedValue();
  });

  afterEach(() => {
    while (wrappers.length > 0) {
      wrappers.pop()?.unmount();
    }
    globalThis.ResizeObserver = OriginalResizeObserver;
    vi.restoreAllMocks();
  });

  function mountApp() {
    const wrapper = mount(App, {
      global: {
        stubs: {
          HomeSidebar: HomeSidebarStub,
          HomeSessionSidebar: HomeSessionSidebarStub,
          HomeWorkspace: HomeWorkspaceStub,
          ConfigPage: ConfigPageStub,
          TooltipProvider: TooltipProviderStub,
        },
      },
    });
    wrappers.push(wrapper);
    return wrapper;
  }

  it("1. gates right sidebar strictly on displayable content and swaps title bar action to copy session ID when empty", async () => {
    window.localStorage.setItem("pony-agent.ui.right-sidebar-open", "true");
    const runtimeStore = useRuntimeStore();
    runtimeStore.sessionId = "sess-copy-123";

    const wrapper = mountApp();
    await nextTick();

    // 无可显示内容：右侧栏不可打开、title bar 仅显示复制会话 ID 按钮
    expect(wrapper.get('[data-testid="home-right-sidebar-shell"]').attributes("data-open")).toBe("false");
    expect(wrapper.find('[data-testid="workspace-right-sidebar-toggle"]').exists()).toBe(false);
    const copyBtn = wrapper.get('[data-testid="app-header-copy-session-id"]');
    await copyBtn.trigger("click");
    expect(navigator.clipboard.writeText).toHaveBeenCalledWith("sess-copy-123");

    // 出现可显示内容（Goal / Plan / Team / Jobs 任一）：切换为右侧栏打开图标并恢复偏好
    const goalStore = useGoalStore();
    goalStore.currentGoal = {
      id: "goal-1",
      session_id: "sess-copy-123",
      objective: "验证侧栏按需打开",
      phase: "executing",
      activation: "active",
      revision: 1,
      roundsStarted: 1,
      maxGoalRounds: 5,
    };
    await nextTick();

    expect(wrapper.find('[data-testid="app-header-copy-session-id"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="workspace-right-sidebar-toggle"]').exists()).toBe(true);
    expect(wrapper.get('[data-testid="home-right-sidebar-shell"]').attributes("data-open")).toBe("true");

    // 内容清空后：自动收回并退回仅显示复制会话 ID 按钮
    goalStore.currentGoal = null;
    await nextTick();

    expect(wrapper.find('[data-testid="workspace-right-sidebar-toggle"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="app-header-copy-session-id"]').exists()).toBe(true);
    expect(wrapper.get('[data-testid="home-right-sidebar-shell"]').attributes("data-open")).toBe("false");

    // 历史子智能体与后台任务也计为可显示内容
    const teamStore = useTeamStore();
    teamStore.historyAgents = [
      {
        session_id: "hist-1",
        title: "历史代理",
        kind: "subagent",
        status: "completed",
        updated_at_ms: 1,
      },
    ];
    await nextTick();
    expect(wrapper.find('[data-testid="workspace-right-sidebar-toggle"]').exists()).toBe(true);

    teamStore.historyAgents = [];
    const jobsStore = useJobsStore();
    jobsStore.jobs = [
      {
        job_id: "job-1",
        command: "npm test",
        description: "test",
        status: "running",
        started_at: 1,
      },
    ];
    await nextTick();
    expect(wrapper.find('[data-testid="workspace-right-sidebar-toggle"]').exists()).toBe(true);
  });

  it("2. renders title bar as translucent frosted glass overlay above workspace so messages can pass underneath", async () => {
    const wrapper = mountApp();
    await nextTick();

    const header = wrapper.get('[data-testid="app-top-header"]');
    expect(header.classes()).toContain("absolute");
    expect(header.classes()).toContain("top-0");
    expect(header.classes()).toContain("backdrop-blur-md");
    expect(header.classes()).toContain("bg-[#fdfbf9]/68");

    // 右侧栏容器保留 pt-11 避让悬浮顶栏
    expect(wrapper.get('[data-testid="home-right-sidebar-shell"]').classes()).toContain("pt-11");
  });

  it("3. dynamically expands bottom composer buffer beyond measured floating composer overlay height so latest message is never occluded", async () => {
    let mockOverlayHeight = 232;
    globalThis.ResizeObserver = class MockResizeObserver {
      private cb: () => void;
      constructor(cb: ResizeObserverCallback) {
        this.cb = () => cb([], this as unknown as ResizeObserver);
        resizeCallbacks.push(this.cb);
      }
      observe() {}
      unobserve() {}
      disconnect() {}
    } as unknown as typeof ResizeObserver;

    const getBoundingClientRectSpy = vi
      .spyOn(HTMLElement.prototype, "getBoundingClientRect")
      .mockImplementation(function (this: HTMLElement) {
        if (this.querySelector?.('[data-testid="workspace-composer-shell"]')) {
          return {
            x: 0,
            y: 500,
            top: 500,
            left: 0,
            right: 800,
            bottom: 500 + mockOverlayHeight,
            width: 800,
            height: mockOverlayHeight,
            toJSON: () => ({}),
          } as DOMRect;
        }
        return {
          x: 0,
          y: 0,
          top: 0,
          left: 0,
          right: 0,
          bottom: 0,
          width: 0,
          height: 0,
          toJSON: () => ({}),
        } as DOMRect;
      });

    const runtimeStore = useRuntimeStore();
    runtimeStore.$patch({
      sessionId: "sess-scroll-1",
      isSubmitting: false,
      phase: "ready",
      messages: [
        {
          id: "m-1",
          turnId: "t-1",
          role: "user",
          content: "你好",
          status: "done",
        },
        {
          id: "m-2",
          turnId: "t-1",
          role: "assistant",
          content: "这是最新一条回复，滚动到底部时必须在输入框上方完全可读。",
          status: "done",
        },
      ],
    });

    const Host = defineComponent({
      render() {
        return h(TooltipProvider, null, {
          default: () => h(HomeWorkspace),
        });
      },
    });

    const wrapper = mount(Host, {
      global: {
        stubs: {
          ScrollArea: ScrollAreaStub,
          TurnDial: true,
          ShortcutsHelpModal: true,
        },
      },
    });
    wrappers.push(wrapper);
    await nextTick();

    // 内容列顶部留出避让悬浮毛玻璃顶栏的内边距
    expect(wrapper.get('[data-testid="workspace-content-column"]').classes()).toContain("pt-14");

    // 底部缓冲区大于实测输入浮层高度（含 24px 阅读留白 + 36px 状态行恒定预留）
    const bufferEl = wrapper.get('[data-testid="workspace-composer-buffer"]').element as HTMLElement;
    expect(Number.parseFloat(bufferEl.style.height)).toBe(232 + 24 + 36);

    // 输入浮层增高（如出现 Ask 面板、附件或遥测栏换行）时，缓冲区同步增大
    mockOverlayHeight = 360;
    resizeCallbacks.forEach((cb) => cb());
    await nextTick();
    expect(Number.parseFloat(bufferEl.style.height)).toBe(360 + 24 + 36);

    // 运行态状态行出现时，缓冲区精确扣减 36px，但仍严格大于输入浮层高度（保留 24px 阅读留白）
    runtimeStore.$patch({
      isSubmitting: true,
      phase: "calling_model",
    });
    await nextTick();
    expect(Number.parseFloat(bufferEl.style.height)).toBe(360 + 24);

    getBoundingClientRectSpy.mockRestore();
  });
});

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent, nextTick } from "vue";
import { mount } from "@vue/test-utils";
import HomeSidebar from "@/components/HomeSidebar.vue";
import { __resetFrontendFlightRecorderForTests } from "@/lib/frontend-flight-recorder";
import { useProviderStore } from "@/stores/providers";
import { useRuntimeStore } from "@/stores/runtime";
import type { ProviderRegistry } from "@/types/provider";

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

const ScrollAreaStub = defineComponent({
  template: '<div class="scroll-area-stub"><slot /></div>'
});

const TooltipStub = defineComponent({
  props: {
    text: {
      type: String,
      default: ""
    }
  },
  template: '<div class="tooltip-stub" :data-tooltip="text"><slot /></div>'
});

function createProviderRegistry(): ProviderRegistry {
  return {
    selectedProviderId: "provider-openai",
    providers: [
      {
        id: "provider-openai",
        name: "OpenAI",
        protocol: "openai",
        baseUrl: "https://api.openai.com/v1",
        apiKeyEnvVar: "OPENAI_API_KEY",
        apiKeyValue: "",
        apiKeyPresent: false,
        selectedModelId: "model-gpt5",
        models: [
          {
            id: "model-gpt5",
            name: "GPT-5",
            model: "gpt-5",
            temperature: 0,
            maxOutputTokens: 4096,
            reasoningEffort: null,
            reasoningBudgetTokens: null,
            capabilityPreset: "open-ai-reasoning",
            capabilities: {
              contextWindowTokens: 128000,
              supportsTools: true,
              supportsStreaming: true,
              supportsImageInput: false,
              supportsReasoning: true
            }
          }
        ]
      }
    ]
  };
}

async function flushAll() {
  await Promise.resolve();
  await nextTick();
  await Promise.resolve();
  await nextTick();
}

async function mountSidebar() {
  const providerStore = useProviderStore();
  providerStore.$patch({
    registry: createProviderRegistry(),
    selectedReasoningEffort: null
  });

  const wrapper = mount(HomeSidebar, {
    global: {
      stubs: {
        ScrollArea: ScrollAreaStub,
        Tooltip: TooltipStub
      }
    }
  });
  await flushAll();
  return wrapper;
}

describe("HomeSidebar", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    __resetFrontendFlightRecorderForTests();
    window.localStorage.clear();
    setActivePinia(createPinia());
    tauriMocks.mockSafeListen.mockResolvedValue(() => {});
    tauriMocks.mockIsTauriAvailable.mockReturnValue(true);
    tauriMocks.mockSafeInvoke.mockResolvedValue(null);
    vi.spyOn(console, "info").mockImplementation(() => {});

    if (!navigator.clipboard) {
      Object.defineProperty(navigator, "clipboard", {
        value: { writeText: vi.fn() },
        configurable: true
      });
    } else {
      vi.spyOn(navigator.clipboard, "writeText").mockResolvedValue();
    }

    const runtimeStore = useRuntimeStore();
    runtimeStore.$patch({
      sessionId: "graph-session",
      sessionList: [],
      sessionOperation: null,
      isSubmitting: false,
      messages: [],
      phase: "ready"
    });
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("右侧栏顶部仅保留复制会话 ID 按钮，不再渲染旧状态段、Tools、Trace 与 Debug，任务区有值时显示", async () => {
    let wrapper = await mountSidebar();
    await flushAll();

    expect(wrapper.find('[data-testid="status-copy-session-id"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="status-panel-toggle"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="sidebar-tasks-toggle"]').exists()).toBe(false);
    expect(wrapper.text()).not.toContain("状态");
    expect(wrapper.text()).not.toContain("Tools");
    expect(wrapper.text()).not.toContain("DEBUG");
    expect(wrapper.find('[data-testid="tools-panel-toggle"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="trace-panel-toggle"]').exists()).toBe(false);
    wrapper.unmount();

    tauriMocks.mockSafeInvoke.mockImplementation(async (cmd) => {
      if (cmd === "plan_mode_get") {
        return {
          sessionId: "session-plan-1",
          active: true,
          plan: "# 测试计划",
          planApproved: false,
          revision: 1
        };
      }
      return null;
    });
    const runtimeStore = useRuntimeStore();
    runtimeStore.$patch({ sessionId: "session-plan-1" });
    const planStore = (await import("@/stores/plan")).usePlanStore();
    await planStore.fetchMode("session-plan-1");

    const wrapperWithPlan = mount(HomeSidebar, {
      global: {
        stubs: {
          ScrollArea: ScrollAreaStub,
          Tooltip: TooltipStub
        }
      }
    });
    await flushAll();
    const tasksToggle = wrapperWithPlan.find('[data-testid="sidebar-tasks-toggle"]');
    expect(tasksToggle.exists()).toBe(true);
    expect(tasksToggle.text()).toContain("任务");
    wrapperWithPlan.unmount();
  }, 10000);

  it("右侧栏条件渲染：有子智能体时显示团队，有任务时合并到统一任务区", async () => {
    let wrapper = await mountSidebar();
    await flushAll();

    expect(wrapper.find('[data-testid="team-roster-toggle"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="sidebar-tasks-toggle"]').exists()).toBe(false);
    wrapper.unmount();

    const teamStore = (await import("@/stores/team")).useTeamStore();
    teamStore.$patch({
      currentSessionId: "graph-session",
      members: [
        {
          target: "lead",
          name: "Lead",
          role: "lead",
          status: "running",
          description: "Leader"
        },
        {
          target: "subagent-1",
          name: "Worker",
          role: "executor",
          status: "active",
          description: "Subagent 1"
        }
      ],
      tasks: [
        {
          task_id: "task-1",
          subject: "Test task",
          description: "desc",
          status: "pending",
          revision: 1,
          created_at_ms: Date.now(),
          write_scopes: [],
          blocked_by: []
        }
      ]
    });

    tauriMocks.mockIsTauriAvailable.mockReturnValue(false);

    const wrapperWithTeam = mount(HomeSidebar, {
      global: {
        stubs: {
          ScrollArea: ScrollAreaStub,
          Tooltip: TooltipStub
        }
      }
    });
    await flushAll();

    const rosterToggle = wrapperWithTeam.find('[data-testid="team-roster-toggle"]');
    expect(rosterToggle.exists()).toBe(true);
    expect(rosterToggle.text()).toContain("团队");
    expect(rosterToggle.text()).not.toContain("队友");

    const tasksToggle = wrapperWithTeam.find('[data-testid="sidebar-tasks-toggle"]');
    expect(tasksToggle.exists()).toBe(true);
    expect(tasksToggle.text()).toContain("任务");
    expect(wrapperWithTeam.text()).not.toContain("任务看板");

    wrapperWithTeam.unmount();
  });

  it("右侧栏不再承载会话操作状态与 build-context 请求细节", async () => {
    const runtimeStore = useRuntimeStore();
    runtimeStore.$patch({
      sessionOperation: "switching",
      sessionSummary: "legacy summary should be shadowed"
    });

    const wrapper = await mountSidebar();
    await flushAll();

    expect(wrapper.find('[data-testid="status-session-summary"]').exists()).toBe(false);
    expect(wrapper.text()).not.toContain("正在切换对话");
    expect(wrapper.text()).not.toContain("legacy summary should be shadowed");
    expect(wrapper.text()).not.toContain("Run phase");
  });

  it("当会话有目标与计划时，在右侧边栏中渲染 GoalBar 并位于任务区上方", async () => {
    tauriMocks.mockSafeInvoke.mockImplementation(async (cmd: string) => {
      if (cmd === "goal_get") {
        return {
          id: "goal-test-1",
          session_id: "graph-session",
          objective: "重构右侧栏与目标展示架构",
          phase: "active",
          activation: "armed",
          revision: 1,
          roundsStarted: 2,
          maxGoalRounds: 10
        };
      }
      if (cmd === "plan_mode_get") {
        return {
          sessionId: "graph-session",
          active: true,
          plan: "# 方案",
          planApproved: false,
          revision: 1
        };
      }
      return null;
    });

    const wrapper = await mountSidebar();
    await flushAll();

    const goalBar = wrapper.find('[data-testid="goal-bar"]');
    expect(goalBar.exists()).toBe(true);
    expect(goalBar.text()).toContain("重构右侧栏与目标展示架构");

    const tasksPanel = wrapper.find('[data-testid="sidebar-tasks-toggle"]');
    expect(tasksPanel.exists()).toBe(true);

    const sections = wrapper.findAll("section");
    expect(sections[0].attributes("data-testid")).toBe("goal-bar");
    expect(sections[1].attributes("data-testid")).toBe("sidebar-tasks-section");
  });
});

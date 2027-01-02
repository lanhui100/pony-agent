import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { mount, type VueWrapper } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import { TooltipProvider } from "reka-ui";
import { defineComponent, h } from "vue";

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

import GoalBar from "@/components/GoalBar.vue";
import ComposerTelemetryBar from "@/components/chat/ComposerTelemetryBar.vue";
import TeamRosterPanel from "@/components/team/TeamRosterPanel.vue";
import { useGoalStore } from "@/stores/goal";
import { useTeamStore } from "@/stores/team";

const mountedWrappers: VueWrapper[] = [];

function trackWrapper<T extends VueWrapper>(wrapper: T): T {
  mountedWrappers.push(wrapper);
  return wrapper;
}

function mountTelemetryBar(props: {
  contextDisplayTokens: number;
  contextWindowTokens: number;
  cacheHitRatio: string;
  toolCallCount?: number;
}) {
  const Host = defineComponent({
    name: "TelemetryBarTestHost",
    setup() {
      return () =>
        h(TooltipProvider, null, {
          default: () => h(ComposerTelemetryBar, props),
        });
    },
  });

  return trackWrapper(mount(Host));
}

function mountTeamRosterPanel() {
  return trackWrapper(mount(TeamRosterPanel, { props: { open: true } }));
}

function collectSvgStrokes(container: {
  findAll: (selector: string) => Array<{
    attributes: (key?: string) => Record<string, string> | string | undefined;
  }>;
}): string[] {
  return container
    .findAll("svg circle, svg path, svg line, svg rect, svg polyline, svg polygon, svg")
    .flatMap((el) => {
      const attrs = el.attributes() as Record<string, string>;
      const strokeAttr = attrs.stroke?.toLowerCase();
      const styleAttr = attrs.style?.toLowerCase() ?? "";
      const values: string[] = [];
      if (strokeAttr) {
        values.push(strokeAttr);
      }
      if (styleAttr.includes("stroke")) {
        values.push(styleAttr);
      }
      return values;
    });
}

function hasStrokeColor(
  container: {
    findAll: (selector: string) => Array<{
      attributes: (key?: string) => Record<string, string> | string | undefined;
    }>;
  },
  hexColor: string,
): boolean {
  const normalized = hexColor.toLowerCase();
  return collectSvgStrokes(container).some((value) => value.includes(normalized));
}

function findInnermostElementContainingText(
  wrapper: VueWrapper,
  targetText: string,
) {
  const matches = wrapper
    .findAll("*")
    .filter((node) => node.text().includes(targetText));

  if (matches.length === 0) {
    return null;
  }

  return matches.reduce((deepest, current) => {
    const deepestHasChildMatch = deepest
      .findAll("*")
      .some((child) => child.text().includes(targetText));
    if (deepestHasChildMatch) {
      return current;
    }
    return current.text().length < deepest.text().length ? current : deepest;
  });
}

function findStatusTextByCardName(wrapper: VueWrapper, name: string): string {
  const statusEl = wrapper
    .findAll('[data-testid="team-roster-status"]')
    .find((el) => {
      const card = el.element.closest('[data-testid="team-roster-card"]');
      return card?.textContent?.includes(name) ?? false;
    });

  expect(statusEl, `Expected status element for ${name}`).toBeTruthy();
  return statusEl!.text();
}

function setTeamRosterState(
  teamStore: ReturnType<typeof useTeamStore>,
  patch: {
    members?: Array<Record<string, unknown>>;
    subagentRuns?: Array<Record<string, unknown>>;
    historyAgents?: Array<Record<string, unknown>>;
  },
) {
  const store = teamStore as unknown as Record<string, unknown>;
  if ("members" in patch) {
    store.members = patch.members;
  }
  if ("subagentRuns" in patch) {
    store.subagentRuns = patch.subagentRuns;
  }
  if ("historyAgents" in patch) {
    store.historyAgents = patch.historyAgents;
  }
}

beforeEach(() => {
  setActivePinia(createPinia());
  vi.clearAllMocks();
  tauriMocks.safeInvoke.mockResolvedValue(null);
  tauriMocks.safeListen.mockResolvedValue(() => {});
  tauriMocks.isTauriAvailable.mockReturnValue(false);
});

afterEach(() => {
  while (mountedWrappers.length > 0) {
    mountedWrappers.pop()?.unmount();
  }
});

describe("desktop-ui-polish-v2 acceptance", () => {
  describe("Module 1: GoalBar", () => {
    function seedActiveGoal(
      goalStore: ReturnType<typeof useGoalStore>,
      overrides: Partial<{
        objective: string;
        phase: "active" | "paused" | "blocked" | "completed";
        roundsStarted: number;
        maxGoalRounds: number;
      }> = {},
    ) {
      goalStore.currentGoal = {
        id: "goal-v2-1",
        session_id: "session-v2-1",
        objective: "完成桌面端 UI 打磨验收",
        phase: "active",
        activation: "manual",
        revision: 1,
        roundsStarted: 3,
        maxGoalRounds: 10,
        ...overrides,
      } as typeof goalStore.currentGoal;
    }

    it("G1: Target icon has no amber color classes", () => {
      const goalStore = useGoalStore();
      seedActiveGoal(goalStore);

      const wrapper = trackWrapper(mount(GoalBar));
      const toggle = wrapper.find('[data-testid="goal-panel-toggle"]');
      const iconSvgs = (toggle.exists() ? toggle : wrapper).findAll("svg");

      expect(iconSvgs.length).toBeGreaterThan(0);
      for (const svg of iconSvgs) {
        const classList = svg.classes();
        expect(classList).not.toContain("text-amber-500");
        expect(classList).not.toContain("dark:text-amber-400");
      }
    });

    it("G2: status text appears before x/y rounds counter inside goal-panel-toggle", () => {
      const goalStore = useGoalStore();
      seedActiveGoal(goalStore, {
        phase: "active",
        roundsStarted: 3,
        maxGoalRounds: 10,
      });

      const wrapper = trackWrapper(mount(GoalBar));
      const toggle = wrapper.find('[data-testid="goal-panel-toggle"]');
      expect(toggle.exists()).toBe(true);

      const text = toggle.text();
      const statusIndex = text.indexOf("活跃中");
      const roundsIndex = text.indexOf("3/10");

      expect(statusIndex).toBeGreaterThanOrEqual(0);
      expect(roundsIndex).toBeGreaterThanOrEqual(0);
      expect(statusIndex).toBeLessThan(roundsIndex);
    });

    it("G3: objective text does not use font-semibold or font-bold (uses font-normal)", () => {
      const objective = "重构缓存命中率与团队状态卡片视觉层级";
      const goalStore = useGoalStore();
      seedActiveGoal(goalStore, { objective });

      const wrapper = trackWrapper(mount(GoalBar));
      const objectiveEl = findInnermostElementContainingText(wrapper, objective);

      expect(objectiveEl).not.toBeNull();
      expect(objectiveEl!.classes()).not.toContain("font-semibold");
      expect(objectiveEl!.classes()).not.toContain("font-bold");
      expect(objectiveEl!.classes()).toContain("font-normal");
    });

    it("G4: removes duplicate rounds footnote and goal-budget-lines element", () => {
      const goalStore = useGoalStore();
      seedActiveGoal(goalStore, {
        roundsStarted: 3,
        maxGoalRounds: 10,
      });

      const wrapper = trackWrapper(mount(GoalBar));

      expect(wrapper.text()).not.toMatch(/轮次\s*:\s*3\s*\/\s*10/);
      expect(wrapper.find('[data-testid="goal-budget-lines"]').exists()).toBe(
        false,
      );
    });
  });

  describe("Module 2: ComposerTelemetryBar", () => {
    it("T1: cache hit ratio >= 90% renders neutral stone color instead of emerald", () => {
      const wrapper = mountTelemetryBar({
        contextDisplayTokens: 20000,
        contextWindowTokens: 100000,
        cacheHitRatio: "95%",
        toolCallCount: 5,
      });

      const cacheEl = wrapper.find('[data-testid="telemetry-cache"]');
      expect(cacheEl.exists()).toBe(true);

      const cacheHtml = cacheEl.html();
      expect(cacheHtml).not.toContain("text-emerald-700");
      expect(hasStrokeColor(cacheEl, "#059669")).toBe(false);
      expect(cacheHtml).toContain("text-stone-500");
      expect(hasStrokeColor(cacheEl, "#78716c")).toBe(true);
    });

    it.each([
      { label: "toolCallCount omitted", toolCallCount: undefined },
      { label: "toolCallCount=0", toolCallCount: 0 },
      { label: "toolCallCount=1", toolCallCount: 1 },
    ])(
      "T2: low cache hit ratio does not warn before 2 tool calls ($label)",
      ({ toolCallCount }) => {
        const wrapper = mountTelemetryBar({
          contextDisplayTokens: 20000,
          contextWindowTokens: 100000,
          cacheHitRatio: "45%",
          ...(toolCallCount !== undefined ? { toolCallCount } : {}),
        });

        const cacheEl = wrapper.find('[data-testid="telemetry-cache"]');
        expect(cacheEl.exists()).toBe(true);

        const cacheHtml = cacheEl.html();
        expect(cacheHtml).not.toContain("text-amber-700");
        expect(hasStrokeColor(cacheEl, "#d97706")).toBe(false);
        expect(cacheHtml).toContain("text-stone-500");
        expect(hasStrokeColor(cacheEl, "#78716c")).toBe(true);
      },
    );

    it("T3: warns when cache hit ratio < 90% and toolCallCount >= 2, neutral at 90%", () => {
      const warningWrapper = mountTelemetryBar({
        contextDisplayTokens: 20000,
        contextWindowTokens: 100000,
        cacheHitRatio: "89%",
        toolCallCount: 2,
      });
      const warningCacheEl = warningWrapper.find(
        '[data-testid="telemetry-cache"]',
      );
      expect(warningCacheEl.exists()).toBe(true);
      expect(warningCacheEl.html()).toContain("text-amber-700");
      expect(hasStrokeColor(warningCacheEl, "#d97706")).toBe(true);

      const neutralWrapper = mountTelemetryBar({
        contextDisplayTokens: 20000,
        contextWindowTokens: 100000,
        cacheHitRatio: "90%",
        toolCallCount: 2,
      });
      const neutralCacheEl = neutralWrapper.find(
        '[data-testid="telemetry-cache"]',
      );
      expect(neutralCacheEl.exists()).toBe(true);
      expect(neutralCacheEl.html()).not.toContain("text-amber-700");
      expect(hasStrokeColor(neutralCacheEl, "#d97706")).toBe(false);
      expect(neutralCacheEl.html()).toContain("text-stone-500");
      expect(hasStrokeColor(neutralCacheEl, "#78716c")).toBe(true);
    });

    it("T4: context usage stays neutral at 70% and warns above 70% (71% and 85%)", () => {
      const atThreshold = mountTelemetryBar({
        contextDisplayTokens: 70000,
        contextWindowTokens: 100000,
        cacheHitRatio: "95%",
        toolCallCount: 3,
      });
      const atThresholdContext = atThreshold.find(
        '[data-testid="telemetry-context"]',
      );
      expect(atThresholdContext.exists()).toBe(true);
      expect(atThresholdContext.html()).toContain("text-stone-500");
      expect(hasStrokeColor(atThresholdContext, "#78716c")).toBe(true);
      expect(atThresholdContext.html()).not.toContain("text-amber-700");
      expect(hasStrokeColor(atThresholdContext, "#d97706")).toBe(false);

      const justAbove = mountTelemetryBar({
        contextDisplayTokens: 71000,
        contextWindowTokens: 100000,
        cacheHitRatio: "95%",
        toolCallCount: 3,
      });
      const justAboveContext = justAbove.find(
        '[data-testid="telemetry-context"]',
      );
      expect(justAboveContext.exists()).toBe(true);
      expect(justAboveContext.html()).toContain("text-amber-700");
      expect(hasStrokeColor(justAboveContext, "#d97706")).toBe(true);

      const highUsage = mountTelemetryBar({
        contextDisplayTokens: 85000,
        contextWindowTokens: 100000,
        cacheHitRatio: "95%",
        toolCallCount: 3,
      });
      const highUsageContext = highUsage.find(
        '[data-testid="telemetry-context"]',
      );
      expect(highUsageContext.exists()).toBe(true);
      expect(highUsageContext.html()).toContain("text-amber-700");
      expect(highUsageContext.html()).not.toContain("text-emerald");
      expect(hasStrokeColor(highUsageContext, "#d97706")).toBe(true);
    });
  });

  describe("Module 3: TeamRosterPanel & Team Store", () => {
    it("R1: non-failed statuses use neutral text-stone-400; only failed uses text-rose-600", () => {
      const teamStore = useTeamStore();
      setTeamRosterState(teamStore, {
        members: [
          {
            target: "alpha",
            name: "Alpha",
            role: "后端",
            description: "处理服务端接口",
            status: "running",
            is_driving: true,
          },
          {
            target: "beta",
            name: "Beta",
            role: "前端",
            description: "优化页面交互",
            status: "active",
            is_driving: false,
          },
          {
            target: "gamma",
            name: "Gamma",
            role: "测试",
            description: "等待人工审批",
            status: "waiting_approval",
            is_driving: false,
          },
          {
            target: "delta",
            name: "Delta",
            role: "审查",
            description: "已完成待命",
            status: "inactive",
            is_driving: false,
          },
        ],
        subagentRuns: [
          {
            session_id: "subagent-11111111-1111-4111-8111-111111111111",
            name: "Echo",
            role: "调研",
            description: "分析完成项",
            status: "completed",
            started_at_ms: 1700000001000,
          },
          {
            session_id: "subagent-22222222-2222-4222-8222-222222222222",
            name: "Foxtrot",
            role: "调研",
            description: "中断任务",
            status: "interrupted",
            started_at_ms: 1700000002000,
          },
          {
            session_id: "subagent-33333333-3333-4333-8333-333333333333",
            name: "Hotel",
            role: "调研",
            description: "失败任务",
            status: "failed",
            started_at_ms: 1700000003000,
          },
        ],
      });

      const wrapper = mountTeamRosterPanel();
      const statuses = wrapper.findAll('[data-testid="team-roster-status"]');
      expect(statuses.length).toBe(7);

      const failedStatuses = statuses.filter((el) =>
        el.classes().includes("text-rose-600"),
      );
      expect(failedStatuses.length).toBe(1);

      const nonFailedStatuses = statuses.filter(
        (el) => !el.classes().includes("text-rose-600"),
      );
      expect(nonFailedStatuses.length).toBe(6);

      for (const el of nonFailedStatuses) {
        expect(el.classes()).toContain("text-stone-400");
        expect(el.classes()).not.toContain("text-emerald-700");
        expect(el.classes()).not.toContain("text-emerald-600");
        expect(el.classes()).not.toContain("text-amber-700");
      }
    });

    it("R2 (live): normalizes non-driving running member, active member, and interrupted subagent statuses", () => {
      const teamStore = useTeamStore();
      setTeamRosterState(teamStore, {
        members: [
          {
            target: "worker-idle",
            name: "WorkerIdle",
            role: "开发",
            description: "非驱动态运行中",
            status: "running",
            is_driving: false,
          },
          {
            target: "worker-standby",
            name: "WorkerStandby",
            role: "开发",
            description: "待命态队员",
            status: "active",
            is_driving: false,
          },
        ],
        subagentRuns: [
          {
            session_id: "subagent-44444444-4444-4444-8444-444444444444",
            name: "InterruptedScout",
            role: "调研",
            description: "中途停止",
            status: "interrupted",
            started_at_ms: 1700000004000,
          },
        ],
        historyAgents: [],
      });

      const wrapper = mountTeamRosterPanel();

      const idleStatus = findStatusTextByCardName(wrapper, "WorkerIdle");
      expect(idleStatus).not.toContain("运行中");
      expect(idleStatus).toContain("空闲");

      const standbyStatus = findStatusTextByCardName(wrapper, "WorkerStandby");
      expect(standbyStatus).not.toContain("运行中");
      expect(standbyStatus).toContain("待命");

      const interruptedStatus = findStatusTextByCardName(
        wrapper,
        "InterruptedScout",
      );
      expect(interruptedStatus).toContain("已中断");
      expect(interruptedStatus).not.toContain("异常");
    });

    it("R2 (historyOnly): normalizes stale running/active statuses in historyAgents", () => {
      const teamStore = useTeamStore();
      setTeamRosterState(teamStore, {
        members: [],
        subagentRuns: [],
        historyAgents: [
          {
            kind: "subagent",
            sessionId: "hist-running",
            name: "HistoryRunning",
            description: "历史残留 running",
            status: "running",
          },
          {
            kind: "teammate",
            sessionId: "hist-active",
            name: "HistoryActive",
            description: "历史残留 active",
            status: "active",
          },
        ],
      });

      const wrapper = mountTeamRosterPanel();

      for (const historyName of ["HistoryRunning", "HistoryActive"]) {
        const historyStatus = findStatusTextByCardName(wrapper, historyName);
        expect(historyStatus).not.toContain("运行中");
        expect(historyStatus).not.toContain("活跃");
        expect(
          historyStatus.includes("已完成") || historyStatus.includes("空闲"),
        ).toBe(true);
      }
    });

    it("R3 (live): hides subagent UUIDs and renders human-readable names with role badge", () => {
      const teamStore = useTeamStore();
      setTeamRosterState(teamStore, {
        members: [],
        subagentRuns: [
          {
            session_id: "subagent-550e8400-e29b-41d4-a716-446655440000",
            description: "调研前端缓存命中率计算逻辑",
            name: undefined,
            role: undefined,
            status: "running",
            started_at_ms: 1700000005000,
          },
          {
            session_id: "subagent-660e8400-e29b-41d4-a716-446655440000",
            name: "Iris",
            role: "调研",
            description: "调研前端缓存逻辑",
            status: "running",
            started_at_ms: 1700000006000,
          },
        ],
        historyAgents: [],
      });

      const wrapper = mountTeamRosterPanel();
      const fullText = wrapper.text();

      expect(fullText).not.toContain("550e8400");
      expect(fullText).not.toContain("subagent-");

      expect(fullText).toContain("研究员");
      expect(fullText).toContain("Iris");

      const badges = wrapper.findAll('[data-testid="team-member-role-badge"]');
      expect(badges.length).toBeGreaterThanOrEqual(2);
      expect(badges.some((badge) => badge.text().includes("调研"))).toBe(true);
      for (const badge of badges) {
        expect(badge.text().trim().length).toBeGreaterThan(0);
      }
    });

    it("R3 (historyOnly): hides subagent UUIDs in historyAgents cards", () => {
      const teamStore = useTeamStore();
      setTeamRosterState(teamStore, {
        members: [],
        subagentRuns: [],
        historyAgents: [
          {
            kind: "subagent",
            sessionId: "subagent-550e8400-e29b-41d4-a716-446655440000",
            name: "subagent-550e8400-e29b-41d4-a716-446655440000",
            description: "研究代码结构",
            status: "completed",
          },
        ],
      });

      const wrapper = mountTeamRosterPanel();
      const fullText = wrapper.text();

      expect(fullText).not.toContain("550e8400");
      expect(fullText).not.toContain("subagent-");
    });

    it("R4: renders last completed message alongside runtime status (running) or final message (completed)", () => {
      const teamStore = useTeamStore();
      setTeamRosterState(teamStore, {
        members: [],
        subagentRuns: [
          {
            session_id: "subagent-running-1",
            name: "Runner",
            role: "分析",
            description: "排查问题",
            status: "running",
            started_at_ms: 1700000007000,
            last_completed_message: "读取文件: src/App.vue",
            runtime_status_text: "执行工具: 搜索文本...",
          },
          {
            session_id: "subagent-done-1",
            name: "Finisher",
            role: "分析",
            description: "输出结论",
            status: "completed",
            started_at_ms: 1700000008000,
            last_completed_message: "执行命令: vitest",
            output_preview: "已完成全部 3 项分析",
          },
        ],
      });

      const wrapper = mountTeamRosterPanel();

      const completedMessages = wrapper.findAll(
        '[data-testid="team-roster-last-completed"]',
      );
      expect(completedMessages.length).toBe(2);
      expect(
        completedMessages.some((el) =>
          el.text().includes("读取文件: src/App.vue"),
        ),
      ).toBe(true);
      expect(
        completedMessages.some((el) => el.text().includes("执行命令: vitest")),
      ).toBe(true);

      const runtimeStatuses = wrapper.findAll(
        '[data-testid="team-roster-runtime-status"]',
      );
      expect(runtimeStatuses.length).toBe(1);
      expect(runtimeStatuses[0].text()).toContain("执行工具: 搜索文本...");

      const finalMessages = wrapper.findAll(
        '[data-testid="team-roster-final-message"]',
      );
      expect(finalMessages.length).toBe(1);
      expect(finalMessages[0].text()).toContain("已完成全部 3 项分析");
    });
  });
});

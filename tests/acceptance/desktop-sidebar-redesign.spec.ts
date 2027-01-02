import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent, nextTick } from "vue";
import { mount, type VueWrapper } from "@vue/test-utils";

const tauriMocks = vi.hoisted(() => ({
  safeInvoke: vi.fn().mockResolvedValue(undefined),
  safeListen: vi.fn().mockResolvedValue(() => {}),
  isTauriAvailable: vi.fn().mockReturnValue(false),
}));

vi.mock("@/lib/tauri", () => ({
  safeInvoke: tauriMocks.safeInvoke,
  safeListen: tauriMocks.safeListen,
  isTauriAvailable: tauriMocks.isTauriAvailable,
}));

import HomeSidebar from "@/components/HomeSidebar.vue";
import ComposerTelemetryBar from "@/components/chat/ComposerTelemetryBar.vue";
import { useRuntimeStore } from "@/stores/runtime";
import { useGoalStore } from "@/stores/goal";
import { usePlanStore } from "@/stores/plan";
import { useTeamStore } from "@/stores/team";
import { useJobsStore } from "@/stores/jobs";

const ScrollAreaStub = defineComponent({
  name: "ScrollArea",
  template: `<div class="scroll-area-stub"><slot /></div>`,
});

const TooltipStub = defineComponent({
  name: "Tooltip",
  props: {
    text: {
      type: String,
      default: "",
    },
  },
  template: `<div class="tooltip-stub" :data-tooltip="text"><slot /></div>`,
});

const mountedWrappers: VueWrapper[] = [];

function mountSidebar() {
  const wrapper = mount(HomeSidebar, {
    global: {
      stubs: {
        ScrollArea: ScrollAreaStub,
        Tooltip: TooltipStub,
      },
    },
  });
  mountedWrappers.push(wrapper);
  return wrapper;
}

function mountTelemetryBar(props: {
  contextDisplayTokens: number | null;
  contextWindowTokens: number | null;
  cacheHitRatio: string;
  ttftMs: number | null;
  tokenGenerationSpeed: number | null;
}) {
  const wrapper = mount(ComposerTelemetryBar, {
    props,
    global: {
      stubs: {
        ScrollArea: ScrollAreaStub,
        Tooltip: TooltipStub,
      },
    },
  });
  mountedWrappers.push(wrapper);
  return wrapper;
}

function seedFullSidebarStores(options?: {
  selectedSubSessionId?: string | null;
}) {
  const runtimeStore = useRuntimeStore();
  const goalStore = useGoalStore();
  const planStore = usePlanStore();
  const teamStore = useTeamStore();
  const jobsStore = useJobsStore();

  const sessionId = "sess-main-001";
  runtimeStore.sessionId = sessionId;
  runtimeStore.openSubSessionView = vi.fn();
  runtimeStore.subSessionTarget = options?.selectedSubSessionId
    ? {
        sessionId: options.selectedSubSessionId,
        parentSessionId: sessionId,
        title: "Coder",
        kind: "teammate",
        status: "running",
        sendTarget: "coder",
      }
    : null;

  goalStore.currentGoal = {
    id: "goal-001",
    session_id: sessionId,
    objective: "重构桌面端右侧边栏与遥测栏",
    phase: "executing",
    activation: "active",
    revision: 2,
    roundsStarted: 1,
    maxGoalRounds: 5,
  };

  planStore.mode = {
    sessionId,
    active: true,
    plan: "1. 更新侧边栏\n2. 更新遥测栏",
    planApproved: true,
    revision: 1,
  };
  planStore.todos = [
    { content: "梳理右侧边栏结构", status: "completed" },
    { content: "移除多余卡片边框", status: "in_progress" },
    { content: "验证折叠独立性", status: "pending" },
  ];

  teamStore.currentSessionId = sessionId;
  jobsStore.currentSessionId = sessionId;

  teamStore.members = [
    {
      target: "reviewer",
      name: "Reviewer",
      role: "独立审查",
      status: "inactive",
      description: "代码与规范审查",
      session_id: "sess-tm-reviewer",
    },
    {
      target: "tester",
      name: "Tester",
      role: "测试验收",
      status: "failed",
      description: "运行端到端验证失败",
      session_id: "sess-tm-tester",
    },
    {
      target: "coder",
      name: "Coder",
      role: "开发实现",
      status: "running",
      description: "正在实现侧边栏重设计",
      session_id: "sess-tm-coder",
    },
  ];

  teamStore.subagentRuns = [
    {
      session_id: "sess-sub-done",
      description: "已完成日志归档",
      status: "completed",
      started_at_ms: 1700000001000,
    },
    {
      session_id: "sess-sub-fail",
      description: "构建缓存清理失败",
      status: "failed",
      started_at_ms: 1700000002000,
      error: "permission denied",
    },
    {
      session_id: "sess-sub-wait",
      description: "等待审批执行部署",
      status: "waiting_approval",
      started_at_ms: 1700000003000,
    },
    {
      session_id: "sess-sub-run",
      description: "正在检索依赖变更",
      status: "running",
      started_at_ms: 1700000004000,
    },
  ];

  teamStore.tasks = [
    {
      task_id: "task-001",
      subject: "完成团队卡片排序",
      description: "错误状态排在中间",
      status: "in_progress",
      owner: "Coder",
      revision: 1,
      created_at_ms: 1700000005000,
      write_scopes: ["src/components/HomeSidebar.vue"],
      blocked_by: [],
    },
    {
      task_id: "task-002",
      subject: "确认遥测栏文案",
      description: "去除公式术语",
      status: "completed",
      owner: "Reviewer",
      revision: 2,
      created_at_ms: 1700000006000,
      write_scopes: ["src/components/chat/ComposerTelemetryBar.vue"],
      blocked_by: [],
    },
  ];

  jobsStore.jobs = [
    {
      job_id: "job-001",
      command: "pnpm test:unit",
      description: "单元测试监控",
      status: "running",
      started_at: 1700000000,
    },
  ];

  return { runtimeStore, goalStore, planStore, teamStore, jobsStore };
}

function getSectionHeaderTitle(section: ReturnType<VueWrapper["findAll"]>[number]) {
  const heading = section.find("button, h2, h3, summary");
  return heading.exists() ? heading.text().trim() : "";
}

function findSectionByTitle(wrapper: VueWrapper, title: string) {
  const sections = wrapper.findAll("section");
  const matched = sections.find((section) => {
    const header = section.find("button, h2, h3, summary");
    const text = header.exists() ? header.text() : section.text();
    return text.includes(title);
  });
  expect(matched, `Expected section containing "${title}" to exist`).toBeTruthy();
  return matched!;
}

function getClassTokens(element: { classes: () => string[] }) {
  return element.classes();
}

describe("Desktop Right Sidebar & Composer Telemetry Bar Redesign", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    vi.clearAllMocks();
  });

  afterEach(() => {
    while (mountedWrappers.length > 0) {
      mountedWrappers.pop()?.unmount();
    }
  });

  it("1. renders session copy button at top without legacy status header or metrics", async () => {
    seedFullSidebarStores();
    const wrapper = mountSidebar();
    await nextTick();

    expect(wrapper.find('[data-testid="status-copy-session-id"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="status-metrics-counts"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="status-metrics-tokens"]').exists()).toBe(false);

    const headerTexts = wrapper
      .findAll("h1, h2, h3, h4, header")
      .map((el) => el.text().trim());
    for (const text of headerTexts) {
      expect(text).not.toBe("状态");
    }
    expect(wrapper.text()).not.toContain("状态");
  });

  it("2. orders all 4 sections correctly, expands them by default, toggles independently, and omits border-b dividers", async () => {
    seedFullSidebarStores();
    const wrapper = mountSidebar();
    await nextTick();

    const sections = wrapper.findAll("section");
    expect(sections.length).toBe(4);

    const expectedOrder = ["目标", "任务", "团队", "后台任务"];
    const actualOrder = sections.map((section) => getSectionHeaderTitle(section));

    expectedOrder.forEach((label, index) => {
      expect(actualOrder[index]).toContain(label);
    });

    // All 4 sections start expanded and have no bottom divider border-b
    for (const section of sections) {
      expect(section.attributes("data-open")).toBe("true");
      expect(getClassTokens(section)).not.toContain("border-b");
    }

    // Collapsing Goal must not collapse Tasks, Team, or Jobs
    const goalSection = sections[0];
    const goalToggle = goalSection.find("button, summary");
    expect(goalToggle.exists()).toBe(true);

    await goalToggle.trigger("click");
    await nextTick();

    expect(sections[0].attributes("data-open")).toBe("false");
    expect(sections[1].attributes("data-open")).toBe("true");
    expect(sections[2].attributes("data-open")).toBe("true");
    expect(sections[3].attributes("data-open")).toBe("true");
  });

  it("3. keeps Goal, Tasks, and Jobs cardless with proper task header, grouping, no strikethrough, and owner badges", async () => {
    seedFullSidebarStores();
    const wrapper = mountSidebar();
    await nextTick();

    const goalSection = findSectionByTitle(wrapper, "目标");
    const tasksSection = findSectionByTitle(wrapper, "任务");
    const jobsSection = findSectionByTitle(wrapper, "后台任务");

    // Cardless Goal container: no card border/background styling on inner containers
    for (const el of goalSection.findAll("div, ul, article")) {
      const classes = getClassTokens(el);
      expect(classes).not.toContain("border-stone-200/80");
      expect(classes).not.toContain("bg-[#fbf8f3]");
    }

    // Tasks header must say "任务", not "任务列表" or "任务看板"
    const tasksHeaderText = getSectionHeaderTitle(tasksSection);
    expect(tasksHeaderText).toContain("任务");
    expect(tasksHeaderText).not.toContain("任务列表");
    expect(tasksHeaderText).not.toContain("任务看板");
    expect(tasksSection.text()).not.toContain("任务列表");
    expect(tasksSection.text()).not.toContain("任务看板");

    // Tasks groups "会话" and "团队" without card borders or hover card classes
    expect(tasksSection.text()).toContain("会话");
    expect(tasksSection.text()).toContain("团队");
    for (const el of tasksSection.findAll("div, ul, li, article")) {
      const classes = getClassTokens(el);
      expect(classes).not.toContain("border-stone-200/80");
      expect(classes).not.toContain("bg-[#fbf8f3]");
      expect(classes.some((cls) => cls.startsWith("hover:bg-"))).toBe(false);
      expect(classes.some((cls) => cls.startsWith("hover:border-"))).toBe(false);
    }

    // Completed tasks must NOT have line-through
    const completedTexts = ["梳理右侧边栏结构", "确认遥测栏文案"];
    for (const taskText of completedTexts) {
      const matchingEl = tasksSection
        .findAll("span, p, div, li")
        .find((el) => el.text().trim() === taskText);
      expect(matchingEl, `Expected completed task "${taskText}" to render`).toBeTruthy();
      expect(getClassTokens(matchingEl!)).not.toContain("line-through");
    }
    for (const el of tasksSection.findAll("*")) {
      expect(getClassTokens(el)).not.toContain("line-through");
    }

    // Team task owners render in lightweight badges
    const ownerBadges = tasksSection.findAll('[data-testid="task-owner-badge"]');
    expect(ownerBadges.length).toBeGreaterThanOrEqual(2);
    const ownerNames = ownerBadges.map((b) => b.text().trim());
    expect(ownerNames).toContain("Coder");
    expect(ownerNames).toContain("Reviewer");

    // Jobs list has no outer card border/background
    for (const el of jobsSection.findAll("div, ul, article")) {
      const classes = getClassTokens(el);
      expect(classes).not.toContain("border-stone-200/80");
      expect(classes).not.toContain("bg-[#fbf8f3]");
    }
  });

  it("4. renders team roster cards with transparent default background, thin border, middle-error sorting, role badges, no subagent label, and selection highlight", async () => {
    seedFullSidebarStores({ selectedSubSessionId: "sess-tm-coder" });
    const wrapper = mountSidebar();
    await nextTick();

    const teamSection = findSectionByTitle(wrapper, "团队");
    expect(teamSection.text()).not.toContain("子智能体");

    const cards = teamSection.findAll('[data-testid="team-roster-card"]');
    // 3 teammates + 4 subagent runs = 7 cards
    expect(cards.length).toBe(7);

    // Every card has thin border (`border`)
    for (const card of cards) {
      expect(getClassTokens(card)).toContain("border");
    }

    // Fixed sort order:
    // Teammates strictly before Sub-agents
    // Teammates: running ("Coder") -> failed ("Tester", middle!) -> inactive ("Reviewer")
    // Sub-agents: running/waiting_approval -> failed (middle!) -> completed
    const cardTexts = cards.map((c) => c.text());

    expect(cardTexts[0]).toContain("Coder");
    expect(cardTexts[1]).toContain("Tester");
    expect(cardTexts[2]).toContain("Reviewer");

    // Sub-agents follow all teammates (indices 3..6)
    const activeSubagents = cardTexts.slice(3, 5);
    expect(activeSubagents.length).toBe(2);
    expect(
      activeSubagents.every(
        (text) => text.includes("运行中") || text.includes("待审批")
      )
    ).toBe(true);
    expect(cardTexts[5]).toContain("构建缓存清理失败");
    expect(cardTexts[6]).toContain("已完成日志归档");

    // Role badge renders for teammates and derived subagents
    const roleBadges = teamSection.findAll('[data-testid="team-member-role-badge"]');
    expect(roleBadges.length).toBeGreaterThanOrEqual(3);
    const roleTexts = roleBadges.map((b) => b.text().trim());
    expect(roleTexts).toContain("开发实现");
    expect(roleTexts).toContain("测试验收");
    expect(roleTexts).toContain("独立审查");

    // Selected card matches runtimeStore.subSessionTarget.sessionId
    const selectedCards = cards.filter((c) => c.attributes("data-selected") === "true");
    expect(selectedCards.length).toBe(1);
    expect(selectedCards[0].text()).toContain("Coder");
    expect(getClassTokens(selectedCards[0])).toContain("bg-white");

    // Unselected cards use transparent default background (not bg-white)
    const unselectedCards = cards.filter((c) => c.attributes("data-selected") !== "true");
    expect(unselectedCards.length).toBe(6);
    for (const card of unselectedCards) {
      const classes = getClassTokens(card);
      expect(classes).not.toContain("bg-white");
      expect(classes).toContain("bg-transparent");
    }
  });

  describe("5. ComposerTelemetryBar", () => {
    it("renders nothing when all metrics are null, empty, or 0", () => {
      const wrapper = mountTelemetryBar({
        contextDisplayTokens: null,
        contextWindowTokens: null,
        cacheHitRatio: "",
        ttftMs: null,
        tokenGenerationSpeed: null,
      });

      expect(wrapper.text().trim()).toBe("");
      expect(wrapper.text()).not.toContain("—");
      expect(wrapper.text()).not.toContain("0%");

      const zeroWrapper = mountTelemetryBar({
        contextDisplayTokens: 0,
        contextWindowTokens: 0,
        cacheHitRatio: "",
        ttftMs: 0,
        tokenGenerationSpeed: 0,
      });

      expect(zeroWrapper.text().trim()).toBe("");
      expect(zeroWrapper.text()).not.toContain("—");
      expect(zeroWrapper.text()).not.toContain("0%");
    });

    it("renders formatted telemetry metrics with tabular-nums and plain user-facing tooltips", () => {
      const wrapper = mountTelemetryBar({
        contextDisplayTokens: 128000,
        contextWindowTokens: 200000,
        cacheHitRatio: "68%",
        ttftMs: 900,
        tokenGenerationSpeed: 58,
      });

      const text = wrapper.text();
      expect(text).toContain("上下文 64%");
      expect(text).toContain("缓存 68%");
      expect(text).toContain("首字 0.9s");
      expect(text).toContain("58 t/s");

      // Uses tabular-nums for stable numeric alignment
      expect(
        wrapper.findAll(".tabular-nums").length > 0 ||
          getClassTokens(wrapper).includes("tabular-nums")
      ).toBe(true);

      // Tooltips are user-facing and exclude engineering formula jargon
      const tooltips = wrapper.findAll(".tooltip-stub");
      expect(tooltips.length).toBeGreaterThanOrEqual(4);
      for (const tip of tooltips) {
        const tooltipText = tip.attributes("data-tooltip") ?? "";
        expect(tooltipText.length).toBeGreaterThan(0);
        expect(tooltipText).not.toContain("Σ(out");
      }
    });
  });
});

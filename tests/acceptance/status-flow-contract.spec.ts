/**
 * Wave-11 验收契约（组件级）— 消息流下方状态条 PA-STATUS-FLOW
 *
 * 权威契约：`.dev-team/contracts/wave-11-status-flow.md` §1（M1–M6）/ §2（DOM 与行为契约）
 * UI-NFR：`.dev-team/nfr-baseline-ui-wave11.json`
 *
 * 本文件为 vitest + jsdom 组件级契约；jsdom 不进行真实布局计算，
 * 因此「物理高度极差 / 逐帧位移 / 真实动画计算值 / Console Error」等物理量
 * 由 `tests/e2e/status-flow-stability.spec.ts` 在真实 Chromium 中断言（M1–M5）。
 * 本文件断言的是可在 DOM 层机械判定的结构契约：槽位常驻、槽位归属、
 * data-visible 语义、单行 nowrap、状态无关的高度类、错误态 AlertCircle、
 * 以及 reduced-motion 的 CSS 契约。
 */
import { mount, type VueWrapper } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import { TooltipProvider } from "reka-ui";
import { nextTick } from "vue";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import HomeWorkspace from "@/components/HomeWorkspace.vue";
import statusBarSource from "@/components/chat/AgentRuntimeStatusBar.vue?raw";
import homeWorkspaceSource from "@/components/HomeWorkspace.vue?raw";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
const stylesSource = readFileSync(resolve(process.cwd(), "src/styles.css"), "utf8");
import { resolveAgentRuntimeStatus } from "@/lib/runtime/status";
import { useRuntimeStore } from "@/stores/runtime";

const SLOT = '[data-testid="workspace-runtime-status-slot"]';
const BAR = '[data-testid="agent-runtime-status-bar"]';
const LABEL = '[data-testid="agent-runtime-status-label"]';
const ICON = '[data-testid="agent-runtime-status-icon"]';
const CONTENT_COLUMN = '[data-testid="workspace-content-column"]';
const COMPOSER_SHELL = '[data-testid="workspace-composer-shell"]';

const TURN_ID = "turn-wave11-contract";

type RuntimeStore = ReturnType<typeof useRuntimeStore>;

let activeWrapper: VueWrapper | null = null;

function setupWorkspace(): { store: RuntimeStore; wrapper: VueWrapper } {
  const pinia = createPinia();
  setActivePinia(pinia);
  const store = useRuntimeStore();
  const wrapper = mount(
    {
      components: { HomeWorkspace, TooltipProvider },
      template: `<TooltipProvider><HomeWorkspace /></TooltipProvider>`
    },
    { global: { plugins: [pinia] }, attachTo: document.body }
  );
  activeWrapper = wrapper;
  return { store, wrapper };
}

/** 等待 Vue 渲染队列与 presentation ticker 的宏任务排空（不使用任意时长 sleep）。 */
async function flush(times = 4) {
  for (let i = 0; i < times; i += 1) {
    await nextTick();
    await new Promise<void>((resolve) => setTimeout(resolve, 0));
  }
  await nextTick();
}

function patchBase(store: RuntimeStore, extra: Record<string, unknown> = {}) {
  store.$patch({
    sessionId: "sess-wave11",
    sessionOperation: null,
    sessionError: null,
    error: null,
    isSubmitting: false,
    activeTurnId: null,
    activeTurnStartedAtMs: null,
    phase: "idle",
    toolActivities: [],
    messages: [],
    ...extra
  });
}

function patchStreaming(store: RuntimeStore, content = "这是已经流式输出的第一段可见内容。") {
  patchBase(store, {
    isSubmitting: true,
    activeTurnId: TURN_ID,
    activeTurnStartedAtMs: Date.now(),
    phase: "calling_model",
    messages: [
      { id: "w11-user", turnId: TURN_ID, role: "user", content: "请开始回答" },
      { id: "w11-assistant", turnId: TURN_ID, role: "assistant", content, status: "pending" }
    ]
  });
}

function patchThinking(store: RuntimeStore) {
  patchBase(store, {
    isSubmitting: true,
    activeTurnId: TURN_ID,
    activeTurnStartedAtMs: Date.now(),
    phase: "calling_model",
    messages: [
      { id: "w11-user", turnId: TURN_ID, role: "user", content: "请开始回答" },
      { id: "w11-assistant", turnId: TURN_ID, role: "assistant", content: "", status: "pending" }
    ]
  });
}

/**
 * F7 回归态：`reasoningContent` 已落盘（`streamBufferReasoning` 为空）+ 正文仍在流式。
 * `resolveAgentRuntimeStatus` 因 `streamingReasoning` 优先于 `phase` 判断而返回 `mode="thinking"`。
 */
function patchReasoningStreaming(store: RuntimeStore, content: string) {
  patchBase(store, {
    isSubmitting: true,
    activeTurnId: TURN_ID,
    activeTurnStartedAtMs: Date.now(),
    phase: "calling_model",
    streamBufferReasoning: "",
    messages: [
      { id: "w11-user", turnId: TURN_ID, role: "user", content: "请开始回答" },
      {
        id: "w11-assistant",
        turnId: TURN_ID,
        role: "assistant",
        content,
        status: "pending",
        reasoningContent: "我先思考一下这个问题"
      }
    ]
  });
}

/** 等待用户授权（mode = waiting_approval，属 F7 白名单外的恒可见 mode）。 */
function patchWaitingApproval(store: RuntimeStore) {
  patchBase(store, {
    isSubmitting: true,
    activeTurnId: TURN_ID,
    activeTurnStartedAtMs: Date.now(),
    phase: "waiting_user",
    messages: [
      { id: "w11-user", turnId: TURN_ID, role: "user", content: "执行命令" },
      {
        id: "w11-assistant",
        turnId: TURN_ID,
        role: "assistant",
        content: "已流式输出的正文内容",
        status: "pending"
      }
    ]
  });
}

function patchToolRunning(store: RuntimeStore) {
  patchBase(store, {
    isSubmitting: true,
    activeTurnId: TURN_ID,
    activeTurnStartedAtMs: Date.now(),
    phase: "calling_tool",
    toolActivities: [
      { id: "w11-act", turnId: TURN_ID, name: "read_file", canonicalToolName: "Read", displayNameZh: "读取文件", status: "running" }
    ],
    messages: [
      { id: "w11-user", turnId: TURN_ID, role: "user", content: "读取文件" },
      { id: "w11-assistant", turnId: TURN_ID, role: "assistant", content: "", status: "pending" }
    ]
  });
}

function patchError(store: RuntimeStore) {
  patchBase(store, {
    isSubmitting: false,
    error: "响应超时，已停止等待",
    messages: [{ id: "w11-user", turnId: TURN_ID, role: "user", content: "长时任务" }]
  });
}

function patchSessionOperation(store: RuntimeStore) {
  patchBase(store, { sessionOperation: "switching" });
}

/** 从组件 <style> 源码中提取 @media (prefers-reduced-motion: reduce) 块体。 */
function extractReducedMotionBlock(css: string): string | null {
  const marker = "prefers-reduced-motion";
  const markerIndex = css.indexOf(marker);
  if (markerIndex < 0) return null;
  const openIndex = css.indexOf("{", markerIndex);
  if (openIndex < 0) return null;
  let depth = 0;
  for (let i = openIndex; i < css.length; i += 1) {
    if (css[i] === "{") depth += 1;
    else if (css[i] === "}") {
      depth -= 1;
      if (depth === 0) return css.slice(openIndex + 1, i);
    }
  }
  return null;
}

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  document.body.innerHTML = "";
});

afterEach(() => {
  activeWrapper?.unmount();
  activeWrapper = null;
});

describe("Wave-11 状态条契约（组件级）", () => {
  it("契约 §2.1/§2.2 槽位常驻：agentRuntimeStatus 非空期间始终存在于 DOM（含流式隐藏期）", async () => {
    const { store, wrapper } = setupWorkspace();

    patchStreaming(store);
    await flush();
    const slotDuringStreaming = wrapper.find(SLOT);
    expect(slotDuringStreaming.exists()).toBe(true);

    const streamingElement = slotDuringStreaming.element;

    patchToolRunning(store);
    await flush();
    const slotDuringTool = wrapper.find(SLOT);
    expect(slotDuringTool.exists()).toBe(true);

    // 常驻 = 同一个 DOM 节点被复用，而非卸载后重建（消除挂载/卸载引发的布局突变）
    expect(slotDuringTool.element).toBe(streamingElement);
    expect(document.body.contains(streamingElement)).toBe(true);
  });

  it("契约 §2.1 槽位归属（wave-14 §9/C14-5 反转）：状态条位于滚动内容列内、不再归属 composer 区域", async () => {
    const { store, wrapper } = setupWorkspace();

    patchStreaming(store);
    await flush();

    const contentColumn = wrapper.find(CONTENT_COLUMN);
    const composerShell = wrapper.find(COMPOSER_SHELL);
    const slot = wrapper.find(SLOT);

    // 前置条件：内容列与 composer 均必须真实渲染，否则本断言无意义
    expect(contentColumn.exists()).toBe(true);
    expect(composerShell.exists()).toBe(true);
    expect(slot.exists()).toBe(true);

    expect(
      contentColumn.element.contains(slot.element),
      "状态条必须位于消息流内容列内（消息流最下方）"
    ).toBe(true);
    expect(
      composerShell.element.contains(slot.element),
      "状态条不得再挂在 composer 区域（wave-11 §2.1 落位已被 §9 反转）"
    ).toBe(false);
  });

  it("契约 §2.4 data-visible 语义：agent消息stream输出正文时平滑隐藏，其余状态保持可见", async () => {
    const { store, wrapper } = setupWorkspace();

    patchStreaming(store);
    await flush();
    expect(
      wrapper.find(SLOT).attributes("data-visible"),
      "正文流式期间隐藏状态条以防视觉竞争和跳动"
    ).toBe("false");

    patchThinking(store);
    await flush();
    expect(wrapper.find(SLOT).attributes("data-visible")).toBe("true");

    patchToolRunning(store);
    await flush();
    expect(wrapper.find(SLOT).attributes("data-visible")).toBe("true");

    patchError(store);
    await flush();
    expect(wrapper.find(SLOT).attributes("data-visible")).toBe("true");

    patchSessionOperation(store);
    await flush();
    expect(wrapper.find(SLOT).attributes("data-visible")).toBe("true");
  });

  // L3-A 审查给出的**可达反例**：会话操作 / 错误态与「末个 turn 的 assistant 为 pending
  // 且有可见流式内容」同时成立时，槽位必须仍然可见（契约 §2.4：只有「无会话操作、无错误、
  // 无工具活动」的纯流式窗口才允许隐藏）。既有 patchSessionOperation/patchError 用 messages:[]
  // 覆盖不到该组合（`runtime.ts` 会话操作窗口 + 缓存 pending assistant）。
  it("契约 §2.4 反例回归：会话操作/错误态 + 末个 turn 仍有 pending 可见内容 → 槽位必须可见", async () => {
    const { store, wrapper } = setupWorkspace();

    patchBase(store, {
      sessionOperation: "initializing",
      isSubmitting: false,
      messages: [
        { id: "w11-so-user", turnId: TURN_ID, role: "user", content: "初始化前的问题" },
        {
          id: "w11-so-assistant",
          turnId: TURN_ID,
          role: "assistant",
          content: "已流式输出的可见内容",
          status: "pending"
        }
      ]
    });
    await flush();
    expect(
      wrapper.find(SLOT).attributes("data-visible"),
      "sessionOperation=initializing 时槽位必须可见"
    ).toBe("true");

    patchBase(store, {
      isSubmitting: false,
      error: "响应超时，已停止等待",
      messages: [
        { id: "w11-err-user", turnId: TURN_ID, role: "user", content: "超时前的问题" },
        {
          id: "w11-err-assistant",
          turnId: TURN_ID,
          role: "assistant",
          content: "已流式输出的可见内容",
          status: "pending"
        }
      ]
    });
    await flush();
    expect(
      wrapper.find(SLOT).attributes("data-visible"),
      "错误态下槽位必须可见"
    ).toBe("true");
  });

  it("契约 §2.3 状态条可见性与 pointer-events 恒为 none", async () => {
    const { store, wrapper } = setupWorkspace();

    // 思考中可见
    patchThinking(store);
    await flush();

    const slot = wrapper.find(SLOT);
    expect(slot.attributes("data-visible")).toBe("true");
    expect(slot.attributes("aria-hidden"), "可见态不得带 aria-hidden").not.toBe("true");

    const pointerEvents = (slot.element as HTMLElement).style.pointerEvents
      || window.getComputedStyle(slot.element).pointerEvents;
    expect(pointerEvents, "不得吞消息区点击/选中").toBe("none");

    // 工具执行态同样可见 + pointer-events none
    patchToolRunning(store);
    await flush();
    const visibleSlot = wrapper.find(SLOT);
    expect(visibleSlot.attributes("data-visible")).toBe("true");
    expect(visibleSlot.attributes("aria-hidden")).not.toBe("true");
    const toolPointerEvents = (visibleSlot.element as HTMLElement).style.pointerEvents
      || window.getComputedStyle(visibleSlot.element).pointerEvents;
    expect(toolPointerEvents).toBe("none");
  });

  it("契约 §2.5 单行不换行：状态条文本链路上存在 nowrap/截断声明且标签文本不含换行", async () => {
    const { store, wrapper } = setupWorkspace();

    patchStreaming(store);
    await flush();

    const nowrapCarriers = [SLOT, BAR, LABEL]
      .map((selector) => wrapper.find(selector))
      .filter((node) => node.exists())
      .filter((node) =>
        node.classes().some((name) => name === "whitespace-nowrap" || name === "truncate")
      );

    expect(nowrapCarriers.length).toBeGreaterThan(0);
    expect(wrapper.find(LABEL).text()).not.toMatch(/[\r\n]/);
  });

  it("契约 §2.5 高度恒定：状态条根节点高度类不随状态变化（物理高度极差见 e2e）", async () => {
    const { store, wrapper } = setupWorkspace();

    const readHeightClasses = () =>
      wrapper
        .find(BAR)
        .classes()
        .filter((name) => /^(min-h-|max-h-|h-)/.test(name))
        .sort()
        .join("|");

    const scenarios: Array<() => void> = [
      () => patchThinking(store),
      () => patchStreaming(store),
      () => patchToolRunning(store),
      () => patchError(store),
      () => patchSessionOperation(store)
    ];

    const observed: string[] = [];
    for (const apply of scenarios) {
      apply();
      await flush();
      expect(wrapper.find(BAR).exists()).toBe(true);
      observed.push(readHeightClasses());
    }

    expect(observed.every((entry) => entry === observed[0])).toBe(true);
    expect(observed[0].length).toBeGreaterThan(0);
  });

  it("契约 §2.8 错误态：保留 AlertCircle 图标且不带 Braille 动效类", async () => {
    const { store, wrapper } = setupWorkspace();

    patchError(store);
    await flush();

    const icon = wrapper.find(ICON);
    expect(icon.exists()).toBe(true);
    expect(icon.classes().some((name) => /lucide-(alert-circle|circle-alert)/.test(name))).toBe(true);
    expect(icon.classes()).not.toContain("runtime-status-braille");
    expect(wrapper.find(LABEL).classes()).toContain("text-rose-600");
  });

  it("契约 §2.6/§3 reduced-motion：样式表与全局双轨属性门控均覆盖 Braille 动效且隐藏态暂停动画", () => {
    const block = extractReducedMotionBlock(statusBarSource);
    expect(block).not.toBeNull();
    const normalized = (block ?? "").replace(/\s+/g, " ");
    expect(normalized).toMatch(/animation(-name)?:\s*none/);
    expect(normalized).toContain("runtime-status-braille");

    // 全局双轨（@media prefers-reduced-motion 与 [data-pds-reduce-motion="true"]）均需冻结 Braille 点阵
    expect(stylesSource).toMatch(/prefers-reduced-motion:\s*reduce[\s\S]*?\.runtime-status-braille-dot/);
    expect(stylesSource).toMatch(/\[data-pds-reduce-motion="true"\]\s*\.runtime-status-braille-dot/);

    // HomeWorkspace 隐藏态暂停 Braille 动画，避免不可见时持续重绘
    expect(homeWorkspaceSource).toMatch(
      /\.runtime-status-slot\[data-visible="false"\]\s*:deep\(\.runtime-status-braille\)[\s\S]*?animation-play-state:\s*paused/
    );
  });

  // 增量复审 T-e（F7）：F1 的 `mode !== "responding"` gate 过宽 —— 当 assistant 已落盘
  // `reasoningContent` 而正文仍在流式时，`resolveAgentRuntimeStatus` 因 `streamingReasoning`
  // 优先返回 `mode="thinking"`，旧 gate 会因此让槽位在整个正文流式期保持可见
  // （R3/M2 对推理模型失效）。F7 把「隐藏资格」收窄为白名单 {responding, thinking}。
  it("契约 §2.4 F7 回归 + §8 C14-1：reasoningContent 已落盘 + 正文流式中（mode=thinking）→ 槽位必须可见", async () => {
    const { store, wrapper } = setupWorkspace();

    // 反假前置：确认该状态确实投射为 mode="thinking"（否则本用例会退化为重复 M2 的 responding 场景）
    const projected = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_model",
      toolActivities: [],
      turnStartedAt: Date.now(),
      streamingReasoning: true,
      hasStreamingContent: true
    });
    expect(projected?.mode).toBe("thinking");

    // 主用例：正文已有可见内容 → 隐藏底部状态
    patchReasoningStreaming(store, "已流式输出的正文内容");
    await flush();
    expect(
      wrapper.find(SLOT).attributes("data-visible"),
      "reasoningContent 已落盘且正文流式中时槽位根据有正文判定隐藏"
    ).toBe("false");

    // 对照组：同状态但正文为空（纯思考）→ 同样可见
    patchReasoningStreaming(store, "");
    await flush();
    expect(
      wrapper.find(SLOT).attributes("data-visible"),
      "纯思考（无可见正文）时槽位必须可见"
    ).toBe("true");
  });

  it("契约 §2.4 F7 白名单：waiting_approval / retrying 不属于可隐藏 mode → 槽位恒可见", async () => {
    const { store, wrapper } = setupWorkspace();

    // waiting_approval：可经 store 抵达（phase="waiting_user"），且此时正文已有可见内容
    patchWaitingApproval(store);
    await flush();
    const approvalMode = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "waiting_user",
      toolActivities: [],
      streamingReasoning: false,
      hasStreamingContent: true
    });
    expect(approvalMode?.mode).toBe("waiting_approval");
    expect(
      wrapper.find(SLOT).attributes("data-visible"),
      "等待授权时槽位必须可见"
    ).toBe("true");

    // retrying：`resolveAgentRuntimeStatus` 在 retryAttempt>0 时返回 mode="retrying"，
    // 但 `src/stores/runtime.ts` 的 agentRuntimeStatus getter **不转发** retryAttempt
    // （全仓仅 `src/lib/runtime/status.ts` 出现该字段）→ 该 mode 无法经 store 抵达槽位路径。
    // 结合 F7 白名单（mode ∉ {responding, thinking} ⇒ 恒可见），它不可能被隐藏；
    // 此处锁定 resolver 契约，避免未来接线 retryAttempt 时静默回归。
    const retryingMode = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_model",
      toolActivities: [],
      streamingReasoning: false,
      hasStreamingContent: true,
      retryAttempt: 1,
      retryMax: 3
    });
    expect(retryingMode?.mode).toBe("retrying");
  });

  it("尾部总高度不变量：状态行挂载/卸载与状态切换期间（含 composer 缓冲补偿）内容列尾部高度恒定为 220px", async () => {
    const { store, wrapper } = setupWorkspace();
    const ROW = '[data-testid="workspace-runtime-status-row"]';
    const BUFFER = '[data-testid="workspace-composer-buffer"]';
    const EXPECTED_TOTAL_TAIL_PX = 220;
    const FIXED_ROW_PX = 36; // h-9 = 2.25rem = 36px（pt-2 8px + h-7 28px）

    const readTailLayout = () => {
      const row = wrapper.find(ROW);
      const slot = wrapper.find(SLOT);
      const buffer = wrapper.get(BUFFER);
      const bufferHeightPx = Number.parseFloat((buffer.element as HTMLElement).style.height || "0");
      if (row.exists()) {
        expect(row.classes()).toContain("h-9");
        expect(row.classes()).toContain("pt-2");
        expect(row.classes()).toContain("overflow-hidden");
        expect(slot.classes()).toContain("h-7");
        expect(slot.classes()).toContain("overflow-hidden");
      }
      return {
        hasRow: row.exists(),
        bufferHeightPx,
        totalTailPx: (row.exists() ? FIXED_ROW_PX : 0) + bufferHeightPx
      };
    };

    // 1. 空闲态（agentRuntimeStatus === null）：无状态行，buffer 占满 220px
    patchBase(store);
    await flush();
    expect(readTailLayout()).toEqual({
      hasRow: false,
      bufferHeightPx: EXPECTED_TOTAL_TAIL_PX,
      totalTailPx: EXPECTED_TOTAL_TAIL_PX
    });

    // 2. 进入思考态：状态行挂载（36px），buffer 自动扣减为 184px，总高度仍为 220px
    patchThinking(store);
    await flush();
    expect(readTailLayout()).toEqual({
      hasRow: true,
      bufferHeightPx: EXPECTED_TOTAL_TAIL_PX - FIXED_ROW_PX,
      totalTailPx: EXPECTED_TOTAL_TAIL_PX
    });

    // 3. 切换为工具执行态与错误态：高度与缓冲保持不变
    patchToolRunning(store);
    await flush();
    expect(readTailLayout().totalTailPx).toBe(EXPECTED_TOTAL_TAIL_PX);

    patchError(store);
    await flush();
    expect(readTailLayout().totalTailPx).toBe(EXPECTED_TOTAL_TAIL_PX);

    // 4. 回到空闲态（turn 结束 / notice 清除）：状态行卸载，buffer 恢复 220px，总高度零变化
    patchBase(store);
    await flush();
    expect(readTailLayout()).toEqual({
      hasRow: false,
      bufferHeightPx: EXPECTED_TOTAL_TAIL_PX,
      totalTailPx: EXPECTED_TOTAL_TAIL_PX
    });

    // 5. CSS 隔离门禁：.runtime-status-row 必须声明 contain: layout style
    expect(homeWorkspaceSource).toMatch(/\.runtime-status-row\s*\{[^}]*contain:\s*layout\s+style/);
  });
});

/**
 * 后台子任务/队友结算时间线与空闲自动唤醒单测：
 * - 运行中 `turn:subagent_settled` 软注入直接落成 `role: "system"` 时间线条目，不进 `pendingQueuedMessages`；
 * - 空闲唤醒不伪造 `role: "user"` 气泡、不覆盖 `draftMessage`、尊重用户排队优先、子会话抽屉与 Provider API Key 预检；
 * - `team_drain_settlements` 在飞期间发生会话切换或用户抢先发送时，通过 `team_requeue_settlements` 回放原队列不丢消息；
 * - `needsWakeup=false` 与用户主动停止（`stopReason === "user"`，含后台/历史态）仅落时间线条目，不自动发模型轮，
 *   `resetSessionRuntimeState()` 不误清抑制，仅用户新一轮 `submitTurn()` 解除抑制；
 * - `buildTurnHistory` 过滤 `role: "system"`，而 `chatMessageFromMessageStateEntry` / `hydrateMessagesFromHistory` 完整保留刷新回放。
 */
import { beforeEach, describe, expect, it, vi } from "vitest";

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

vi.mock("@/lib/runtime/utils", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/runtime/utils")>();
  return {
    ...actual,
    waitForNextPaint: () => Promise.resolve(),
    runLowPriorityTurnWork: (callback: () => void) => callback(),
  };
});

import {
  buildTurnHistory,
  chatMessageFromMessageStateEntry,
  hydrateMessagesFromHistory,
} from "@/lib/runtime/messages";
import { useProviderStore } from "@/stores/providers";
import {
  canDrainIdleSubagentSettlements,
  drainIdleSubagentSettlements,
  startSubagentSettlementWakeup,
} from "../subagent-settlement";
import {
  isSubagentSettlementAutoWakeSuppressed,
  resetSubagentSettlementPolicyForTest,
  setTeamSubSessionOpen,
} from "../subagent-settlement-policy";
import { BASE_TIME, drainMicrotasks, SESSION_ID, setupRuntimeHarness } from "./harness";

const harness = setupRuntimeHarness(tauriMocks);
const TURN_ID = String(BASE_TIME);

function configureProvider(options?: { apiKeyPresent?: boolean; apiKeyValue?: string }) {
  const providerStore = useProviderStore();
  providerStore.registry = {
    providers: [
      {
        id: "prov-1",
        name: "OpenAI",
        protocol: "openai",
        baseUrl: "https://api.openai.com/v1",
        authType: "bearer",
        apiKeyPresent: options?.apiKeyPresent ?? true,
        apiKeyValue: options?.apiKeyValue ?? "sk-test",
        enabled: true,
        models: [{ id: "m-1", name: "gpt-test", model: "gpt-test" }],
        selectedModelId: "m-1",
      } as never,
    ],
    selectedProviderId: "prov-1",
  } as never;
}

describe("subagent settlement timeline & idle wakeup", () => {
  beforeEach(() => {
    resetSubagentSettlementPolicyForTest();
  });

  it("运行中收到 turn:subagent_settled 时直接写入 system 时间线条目且不进排队队列", async () => {
    const store = harness.getStore();
    const backend = harness.backend();
    backend
      .routeValue("resolve_graph_run_submission_plan", { command: "start_graph_run_stream", runId: null })
      .routeValue("start_graph_run_stream", { run: { id: "run-1" }, turnId: TURN_ID });

    store.$patch({ sessionId: SESSION_ID, phase: "idle" });
    store.draftMessage = "继续检查模块 A";
    await store.submitTurn();

    store.draftMessage = "未发出的草稿";

    backend.emit("turn:subagent_settled", {
      sessionId: SESSION_ID,
      turnId: TURN_ID,
      kind: "subagent_settled",
      text: "后台任务「检查鉴权边界」已完成，正在整合结果",
    });

    // 同内容重复事件应去重
    backend.emit("turn:subagent_settled", {
      sessionId: SESSION_ID,
      turnId: TURN_ID,
      kind: "subagent_settled",
      text: "后台任务「检查鉴权边界」已完成，正在整合结果",
    });

    // 跨会话事件必须被忽略
    backend.emit("turn:subagent_settled", {
      sessionId: "other-session",
      turnId: TURN_ID,
      kind: "subagent_settled",
      text: "不应落到当前会话",
    });

    const systemMsgs = store.messages.filter((m) => m.role === "system");
    expect(systemMsgs).toHaveLength(1);
    expect(systemMsgs[0]?.turnId).toBe(TURN_ID);
    expect(systemMsgs[0]?.content).toBe("后台任务「检查鉴权边界」已完成，正在整合结果");
    expect(store.pendingQueuedMessages).toHaveLength(0);
    expect(store.draftMessage).toBe("未发出的草稿");

    // buildTurnHistory 必须过滤掉 system 条目
    const history = buildTurnHistory(store.messages);
    expect(history.every((item) => item.role === "user" || item.role === "assistant")).toBe(true);
  });

  it("空闲态拉取到 needsWakeup=true 结算时：落 system 条目、不伪造 user 气泡、保留草稿并发起 Lead 唤醒", async () => {
    configureProvider();
    const store = harness.getStore();
    const backend = harness.backend();
    backend
      .routeValue("team_drain_settlements", {
        notices: [
          {
            parent_session_id: SESSION_ID,
            subagent_id: "sub-1",
            description: "扫描路由表",
            stop_reason: "completed",
            output_preview: "发现 3 个未鉴权接口",
            error: null,
            settled_at_ms: 100,
          },
        ],
        message: "[后台子任务已完成] 扫描路由表：发现 3 个未鉴权接口",
        displayText: "后台任务「扫描路由表」已完成",
        needsWakeup: true,
      })
      .routeValue("resolve_graph_run_submission_plan", { command: "start_graph_run_stream", runId: null })
      .routeValue("start_graph_run_stream", { run: { id: "run-settle-1" }, turnId: "turn-settle" });

    store.$patch({ sessionId: SESSION_ID, phase: "idle" });
    store.draftMessage = "用户正在编辑的草稿";

    const woken = await drainIdleSubagentSettlements(store, { hasActiveSubSession: false });
    expect(woken).toBe(true);
    expect(store.draftMessage).toBe("用户正在编辑的草稿");
    expect(store.pendingQueuedMessages).toHaveLength(0);
    expect(store.messages.filter((m) => m.role === "user")).toHaveLength(0);

    const systemMsgs = store.messages.filter((m) => m.role === "system");
    expect(systemMsgs).toHaveLength(1);
    expect(systemMsgs[0]?.content).toBe("后台任务「扫描路由表」已完成");
    expect(store.activeTurnId).toBe(systemMsgs[0]?.turnId);
    expect(store.isSubmitting).toBe(true);
  });

  it("Provider 缺少 API Key 时仅落 system 时间线条目，不发起空跑轮也不卡死 isSubmitting", async () => {
    configureProvider({ apiKeyPresent: false, apiKeyValue: "" });
    const store = harness.getStore();
    store.$patch({ sessionId: SESSION_ID, phase: "idle" });

    const woken = await startSubagentSettlementWakeup(
      store,
      "[后台子任务已完成] 扫描路由表",
      "后台任务「扫描路由表」已完成",
      true
    );
    expect(woken).toBe(false);
    expect(store.isSubmitting).toBe(false);
    expect(store.messages.some((m) => m.role === "system" && m.content === "后台任务「扫描路由表」已完成")).toBe(true);
  });

  it("needsWakeup=false（如全部 cancelled）仅落 system 条目，不发起 Lead 唤醒", async () => {
    configureProvider();
    const store = harness.getStore();
    const backend = harness.backend();
    backend.routeValue("team_drain_settlements", {
      notices: [
        {
          parent_session_id: SESSION_ID,
          subagent_id: "sub-2",
          description: "已取消的任务",
          stop_reason: "cancelled",
          output_preview: null,
          error: null,
          settled_at_ms: 200,
        },
      ],
      message: "[后台子任务已取消] 已取消的任务",
      displayText: "后台任务「已取消的任务」已取消",
      needsWakeup: false,
    });

    store.$patch({ sessionId: SESSION_ID, phase: "idle" });
    const woken = await drainIdleSubagentSettlements(store, { hasActiveSubSession: false });
    expect(woken).toBe(false);
    expect(store.isSubmitting).toBe(false);
    expect(store.messages.filter((m) => m.role === "system")).toHaveLength(1);
    expect(store.messages.filter((m) => m.role === "system")[0]?.content).toBe("后台任务「已取消的任务」已取消");
  });

  it("team_drain_settlements 在飞期间发生会话切换时，回放原宿主队列且不串写新会话", async () => {
    configureProvider();
    const store = harness.getStore();
    const backend = harness.backend();
    const notices = [
      {
        parent_session_id: SESSION_ID,
        subagent_id: "sub-race",
        description: "竞态保护测试",
        stop_reason: "completed",
        output_preview: "ok",
        error: null,
        settled_at_ms: 300,
      },
    ];
    let resolveDrain!: (val: unknown) => void;
    backend.route("team_drain_settlements", () => new Promise((r) => { resolveDrain = r; }));
    backend.routeValue("team_requeue_settlements", { requeued: 1 });

    store.$patch({ sessionId: SESSION_ID, phase: "idle" });
    const drainPromise = drainIdleSubagentSettlements(store, { hasActiveSubSession: false });
    await drainMicrotasks();

    // 在飞期间切换到另一个会话
    store.$patch({ sessionId: "session-other" });
    resolveDrain({
      notices,
      message: "[后台子任务已完成] 竞态保护测试",
      displayText: "后台任务「竞态保护测试」已完成",
      needsWakeup: true,
    });

    const woken = await drainPromise;
    expect(woken).toBe(false);
    expect(store.messages.filter((m) => m.role === "system")).toHaveLength(0);
    expect(tauriMocks.mockSafeInvoke).toHaveBeenCalledWith("team_requeue_settlements", {
      sessionId: SESSION_ID,
      notices,
    });
  });

  it("用户排队队列非空或子会话抽屉打开时，暂缓消费空闲结算", async () => {
    const store = harness.getStore();
    store.$patch({ sessionId: SESSION_ID, phase: "idle" });

    store.enqueueMessage("用户先排队的问题", "queue");
    expect(canDrainIdleSubagentSettlements(store, false)).toBe(false);

    store.dequeueNextMessage();
    setTeamSubSessionOpen(true);
    expect(canDrainIdleSubagentSettlements(store)).toBe(false);

    setTeamSubSessionOpen(false);
    expect(canDrainIdleSubagentSettlements(store)).toBe(true);
  });

  it("用户主动停止后抑制后台自动唤醒；切会话/resetSessionRuntimeState 不误清，仅新一轮 submitTurn 解除", async () => {
    configureProvider();
    const store = harness.getStore();
    const backend = harness.backend();
    backend
      .routeValue("resolve_graph_run_submission_plan", { command: "start_graph_run_stream", runId: null })
      .routeValue("start_graph_run_stream", { run: { id: "run-cancel" }, turnId: TURN_ID })
      .routeValue("load_retrieved_context", null);

    store.$patch({ sessionId: SESSION_ID, phase: "idle" });
    store.draftMessage = "先停掉";
    await store.submitTurn();

    backend.emit("turn:cancelled", {
      sessionId: SESSION_ID,
      turnId: TURN_ID,
      stopReason: "user",
      error: "stopped_by_user",
    });
    await drainMicrotasks();

    expect(isSubagentSettlementAutoWakeSuppressed(SESSION_ID)).toBe(true);

    // 切会话内部调用 resetSessionRuntimeState 不得误清旧会话抑制态
    store.resetSessionRuntimeState();
    expect(isSubagentSettlementAutoWakeSuppressed(SESSION_ID)).toBe(true);

    // 抑制期间只落时间线条目，不自动发起模型轮
    const wokenWhileSuppressed = await startSubagentSettlementWakeup(
      store,
      "[后台子任务已完成] 扫描完成",
      "后台任务「扫描完成」已完成",
      true
    );
    expect(wokenWhileSuppressed).toBe(false);
    expect(store.isSubmitting).toBe(false);
    expect(store.messages.some((m) => m.role === "system" && m.content === "后台任务「扫描完成」已完成")).toBe(true);

    // 用户重新提交新一轮后解除抑制
    store.draftMessage = "继续吧";
    await store.submitTurn();
    expect(isSubagentSettlementAutoWakeSuppressed(SESSION_ID)).toBe(false);
  });

  it("chatMessageFromMessageStateEntry 与 hydrateMessagesFromHistory 在刷新后保留 system 通知", () => {
    const parsed = chatMessageFromMessageStateEntry({
      messageId: "sys-1",
      turnId: "turn-1",
      role: "system",
      content: "后台任务「日志巡检」已完成",
      status: "done",
    });
    expect(parsed?.role).toBe("system");
    expect(parsed?.content).toBe("后台任务「日志巡检」已完成");

    const hydrated = hydrateMessagesFromHistory(
      [
        { role: "user", content: "检查日志", turnId: "turn-1" },
        { role: "assistant", content: "已整合完成", turnId: "turn-1" },
      ],
      [
        { id: "sys-mid", turnId: "turn-1", role: "system", content: "后台任务「日志巡检」已完成，正在整合结果", status: "done" },
        { id: "sys-solo", turnId: "turn-solo", role: "system", content: "后台任务「清理缓存」已取消", status: "done" },
      ],
      []
    );
    expect(hydrated.some((m) => m.role === "system" && m.turnId === "turn-1")).toBe(true);
    expect(hydrated.some((m) => m.role === "system" && m.turnId === "turn-solo")).toBe(true);
  });

  it("空闲态收到 session:settlement_ready 推送时立即唤醒当前会话（不依赖侧边栏轮询）", async () => {
    configureProvider();
    const store = harness.getStore();
    const backend = harness.backend();
    store.$patch({ sessionId: SESSION_ID, phase: "idle" });
    await store.initializeTurnEvents();

    backend
      .routeValue("team_drain_settlements", {
        notices: [
          {
            parent_session_id: SESSION_ID,
            subagent_id: "job:push-job-1",
            description: "后台推送测试作业",
            stop_reason: "completed",
            output_preview: "build ok",
            error: null,
            settled_at_ms: 100,
            actor_kind: "job",
          },
        ],
        message: "[子智能体结算通知]\n- job:push-job-1 已完成",
        displayText: "✓︎ 后台作业「后台推送测试作业」任务完成，已报告 lead",
        needsWakeup: true,
      })
      .routeValue("resolve_graph_run_submission_plan", { command: "start_graph_run_stream", runId: null })
      .routeValue("start_graph_run_stream", { run: { id: "run-push-1" }, turnId: "turn-push-1" });

    // 跨会话推送不得触发本会话 drain
    backend.emit("session:settlement_ready", { sessionId: "other-session" });
    await drainMicrotasks();
    expect(backend.callsFor("team_drain_settlements")).toHaveLength(0);

    // 本会话推送立即触发 drain 与唤醒
    backend.emit("session:settlement_ready", { sessionId: SESSION_ID });
    await drainMicrotasks();
    expect(backend.callsFor("team_drain_settlements")).toHaveLength(1);
    expect(backend.callsFor("start_graph_run_stream")).toHaveLength(1);
    expect(
      store.messages.some(
        (m) => m.role === "system" && m.content.includes("后台推送测试作业")
      )
    ).toBe(true);
  });
});

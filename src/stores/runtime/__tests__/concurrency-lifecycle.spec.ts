/**
 * 场景 6（task-1）· 并发与生命周期 + store 表面契约（84 state / 19 getters / 99 actions）
 *
 * 覆盖：
 * - 并发 `initializeTurnEvents()` 幂等（单例 initPromise，16 个监听器只注册一次）；
 * - `disposeTurnEvents()` 在初始化中途调用：先等在飞 init 落定再清理，全部句柄 unlisten，可重新注册；
 * - delta 风暴 5000 条（固定次数循环 + 固定毫秒推进，确定性，无 sleep）；
 * - store 表面契约：状态键/getter/action 名字集合与 fact-map 逐项对账，
 *   并机械校验「已覆盖 ∪ 未覆盖 == 全部 action」，保证覆盖自评不隐瞒。
 */
import { describe, expect, it, vi } from "vitest";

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

vi.mock("@/lib/runtime/utils", async (importOriginal) => {
  const actual = await importOriginal<typeof import("@/lib/runtime/utils")>();
  return {
    ...actual,
    waitForNextPaint: () => Promise.resolve(),
    runLowPriorityTurnWork: (callback: () => void) => callback()
  };
});

import { advance, BASE_TIME, drainMicrotasks, SESSION_ID, setupRuntimeHarness } from "./harness";

const harness = setupRuntimeHarness(tauriMocks);
const TURN_ID = String(BASE_TIME);

/** fact-map §1 的 84 状态键（按域排序，作为逐项对账基线）。 */
const STATE_KEYS = [
  // D1 会话目录与生命周期（11）
  "sessionId", "sessionList", "sessionOperation", "sessionHydrating", "deletingSessionSet",
  "sessionSwitchToken", "sessionError", "sessionNotice", "runningSessionMap", "completedSessionSet", "failedSessionSet",
  "subSessionTarget",
  // D2 工作区树（5）
  "workspaceList", "workspaceListLoaded", "sidebarOpInflightSet", "activeWorkspaceId", "sessionWorkspaceId",
  // D3 轮次执行与流式传输（20）
  "phase", "isSubmitting", "activeTurnId", "activeTurnStartedAtMs", "activeRunId", "activeStreamKind",
  "retryProgress", "browserPreviewRunToken", "streamBufferTurnId", "streamBufferText", "streamBufferReasoning",
  "streamFlushTimerId", "deferredPersistTimerId", "submissionWatchdogTimerId", "eventsReady",
  "streamDebugDeltaCount", "streamDebugFlushCount", "streamDebugTextCharsReceived", "streamDebugTextCharsFlushed",
  // D4 消息与输入（10）
  "messages", "draftMessage", "pendingAttachments", "attachmentAssets", "sessionSummary", "error",
  "toolActivities", "traceSteps", "retrievedContext", "messageRevision",
  // D5 遥测/指标/Provider 标注（18）
  "traceTimeline", "turnTraceHistory", "eventCursorByTurnId", "liveMetrics", "activeProviderCallRecords",
  "providerRequestedName", "providerName", "providerProtocol", "providerModel", "providerSource", "providerMode",
  "fallbackReason", "inputTokens", "outputTokens", "totalTokens", "firstTokenLatencyMs",
  "pendingThrottledTraceTimeline", "traceTimelineThrottleTimerId",
  // D6 历史/分支/检查点（13）
  "visibleNodeId", "branchHeadNodeId", "activeBranchId", "cursorVersion", "historyCursorMode", "historyNodes",
  "historyBranches", "initialRollbackActive", "latestExecutionCheckpoint", "latestGraphRunSubmissionPlan",
  "latestGraphRunControlBoundaryEvidence", "latestRunControlAuditSummary", "latestHistoryStateAuditSummary",
  // D7 队列与授权策略（3）
  "pendingQueuedMessages", "queueDeliveryMode", "toolAuthorizationMode",
  // D8 健康与能力目录（4）
  "health", "availableTools", "capabilitySources", "capabilities"
];

/** fact-map §2 的 19 getter。 */
const GETTER_NAMES = [
  "phaseLabel", "isHistoricalMode", "isSessionDeleting", "conversationCheckpointEntries", "isSessionRunning",
  "failedTurnRetry", "agentRuntimeStatus", "formattedSessionCost", "isCostBudgetExceeded",
  "costBudgetWarningMessage", "formattedGovernanceCost", "governanceBlockDetail",
  "activeTraceId", "sessionTotalCostUsd", "hasUnpricedTurns", "usageGovernanceSummary",
  "canSubmitPrompt", "isInputDisabled", "isInSubSession"
];

/**
 * fact-map §3 标称 96；实测 action = **97**（多出 `performHistoryOperation:2073`，fact-map 未登记）。
 * 见交付报告「fact-map 与代码事实差异」。
 */
const ACTION_NAMES = [
  "overrideGovernanceBlock", "fetchUsageGovernanceSummary", "resetSessionRuntimeState",
  "cancelDeferredPersist", "cancelStreamFlush", "resetStreamDebugMetrics", "flushBufferedStreamText",
  "scheduleStreamFlush", "cancelBrowserPreviewTurn", "scheduleDeferredPersist", "startSubmissionWatchdog",
  "rearmSubmissionWatchdog", "handleSubmissionWatchdogTimeout", "clearSubmissionWatchdog", "persistHistory",
  "updatePersistedBackgroundSession", "getAttachmentAssets", "applyHistoryState", "applyMessageStateSnapshot",
  "applyMessageStateDelta", "loadSessionCatalog", "loadSessionRuntimeViewState", "applyExecutionCheckpoint",
  "loadSessionState", "loadRetrievedContextState", "resolveDerivedSessionRun", "applySessionSnapshot",
  "rollbackToInitialState", "rollbackToTurnBoundary", "performHistoryOperation", "checkoutHistoryNode",
  "findCheckpointTurnIdByNodeId", "restoreBranchHead", "forkHistoryNode", "switchHistoryBranch",
  "switchSession", "loadWorkspaces", "normalizeActiveWorkspace", "createNewWorkspace", "isSidebarOpInflight",
  "renameWorkspace", "deleteWorkspace", "renameSession", "enterFreshSession", "archiveSession",
  "unarchiveSession", "activateWorkspace", "createSession", "deleteSession", "initializeSessions",
  "upsertTurnTrace", "shouldProcessTurnEvent", "commitTurnEventCursor", "resolveTurnTraceTimeline",
  "commitTurnTraceTimeline", "updateActiveTraceTimeline", "publishTraceTimeline", "enqueueMessage",
  "promoteToSteer", "removeQueuedMessage", "toggleQueueDeliveryMode", "setQueueDeliveryMode",
  "setToolAuthorizationMode", "dequeueNextMessage", "scheduleThrottledTraceTimeline",
  "flushPendingTraceTimeline", "clearPendingTraceTimeline", "updateActiveModelTraceFromAssistant",
  "applyTurnTokenStats", "applyActiveProviderCallRecords", "applyMetricsSnapshot", "applyOutputEnd",
  "clearTimeoutRetryPlaceholder", "applyTurnRetryProgress", "ensureAssistantMessage", "syncToolMessages",
  "setDraftMessage", "recallLastUserMessage", "setPendingAttachments", "clearPendingAttachments",
  "removePendingAttachment", "addPendingAttachments", "addPendingAttachmentPaths", "fetchHealth", "fetchAvailableTools",
  "fetchCapabilitySources", "fetchCapabilities", "inspectCapability", "inspectCapabilitySource",
  "initializeTurnEvents", "disposeTurnEvents", "registerTurnEventListeners", "runBrowserPreviewTurn",
  "stopTurn", "enterStoppingPhase", "setSessionNotice", "retryLastTurn", "submitTurn",
  "openSubSessionView", "closeSubSessionView", "adoptHostTurn", "recordAskAnswerMessage"
];

/** 本套件实际驱动到的 action（直接调用，或由所驱动流程/事件必然触发）。 */
const COVERED_ACTIONS = [
  "submitTurn", "initializeTurnEvents", "disposeTurnEvents", "registerTurnEventListeners",
  "applyOutputEnd", "applyTurnTokenStats", "ensureAssistantMessage", "syncToolMessages",
  "applyMetricsSnapshot", "applyActiveProviderCallRecords", "applyTurnRetryProgress",
  "clearTimeoutRetryPlaceholder", "publishTraceTimeline", "commitTurnTraceTimeline", "upsertTurnTrace",
  "updateActiveTraceTimeline", "updateActiveModelTraceFromAssistant", "scheduleStreamFlush",
  "flushBufferedStreamText", "cancelStreamFlush", "resetStreamDebugMetrics", "scheduleDeferredPersist",
  "cancelDeferredPersist", "startSubmissionWatchdog", "rearmSubmissionWatchdog",
  "handleSubmissionWatchdogTimeout", "clearSubmissionWatchdog", "persistHistory",
  "resetSessionRuntimeState", "applySessionSnapshot", "applyExecutionCheckpoint", "loadSessionState",
  "loadSessionRuntimeViewState", "loadSessionCatalog", "initializeSessions", "switchSession",
  "checkoutHistoryNode", "switchHistoryBranch", "performHistoryOperation", "applyMessageStateSnapshot",
  "applyMessageStateDelta", "applyHistoryState", "enqueueMessage", "promoteToSteer", "removeQueuedMessage",
  "toggleQueueDeliveryMode", "setQueueDeliveryMode", "setToolAuthorizationMode", "dequeueNextMessage",
  "setDraftMessage", "setPendingAttachments", "clearPendingAttachments", "recallLastUserMessage",
  "flushPendingTraceTimeline", "clearPendingTraceTimeline", "shouldProcessTurnEvent", "commitTurnEventCursor",
  // Wave 2a（B277）：等价测试见 `equivalence-wave2a.spec.ts`（宿主命令边界 + 状态转移）。
  "fetchHealth", "fetchAvailableTools", "fetchCapabilitySources", "fetchCapabilities", "inspectCapability", "inspectCapabilitySource", "overrideGovernanceBlock", "fetchUsageGovernanceSummary", "stopTurn", "enterStoppingPhase", "setSessionNotice", "addPendingAttachments", "addPendingAttachmentPaths", "removePendingAttachment", "getAttachmentAssets",
  // Wave 2b（B277）：等价测试见 `equivalence-wave2b.spec.ts`（D1 会话目录写 + D2 工作区注册表）。
  "loadWorkspaces", "createNewWorkspace", "renameWorkspace", "deleteWorkspace",
  "renameSession", "archiveSession", "unarchiveSession",
  // Wave 2c（B277）：激活态 / inflight 守卫 / 节流归属 / 续跑入口，见 `equivalence-wave2c.spec.ts`。
  "activateWorkspace", "normalizeActiveWorkspace", "isSidebarOpInflight",
  "scheduleThrottledTraceTimeline", "retryLastTurn",
  // Wave 2d（B277）：轮次撤回 / 初始态回滚 / 检索上下文，见 `equivalence-wave2d.spec.ts`。
  "rollbackToTurnBoundary", "rollbackToInitialState", "loadRetrievedContextState",
  // Wave 2e（B277）：trace 时间线解析 / 节点反查轮次 / 浏览器预览轮与取消，见 `equivalence-wave2e.spec.ts`。
  "resolveTurnTraceTimeline", "findCheckpointTurnIdByNodeId",
  "runBrowserPreviewTurn", "cancelBrowserPreviewTurn"
];

/** 未覆盖 action + 结构性原因（不得省略：覆盖自评要与代码事实可机械对账）。 */
const UNCOVERED_ACTIONS: Array<{ name: string; reason: string }> = [
  { name: "deleteSession", reason: "D1 删除语义（会话目录 + 回落策略）" },
  { name: "createSession", reason: "D1 新建会话（UUID + 列表投影）" },
  { name: "enterFreshSession", reason: "D1 空白会话落点（UUID + 列表投影）" },
  { name: "forkHistoryNode", reason: "D1 分叉（需宿主历史写能力）" },
  { name: "restoreBranchHead", reason: "D1 恢复 branch head（需宿主历史写能力）" },
  { name: "resolveDerivedSessionRun", reason: "宿主 run 派生（同上）" },
  { name: "updatePersistedBackgroundSession", reason: "后台会话轮事件（需先切走后持续收流）" },
  { name: "openSubSessionView", reason: "子会话视图契约，由 sub-session-view.spec.ts 覆盖（本文件不覆盖）" },
  { name: "closeSubSessionView", reason: "子会话视图契约，由 sub-session-view.spec.ts 覆盖（本文件不覆盖）" },
  { name: "adoptHostTurn", reason: "桌面端宿主续轮接管契约，由 tests/desktop-ask-approval-resume.spec.ts 覆盖" },
  { name: "recordAskAnswerMessage", reason: "Ask 用户回答消息落盘契约，由 tests/desktop-ask-approval-resume.spec.ts 覆盖" },
];

const EXPECTED_LISTENER_NAMES = [
  "session:settlement_ready",
  "turn:cancelled",
  "turn:checkpoint_persisted",
  "turn:completed",
  "turn:delta",
  "turn:failed",
  "turn:hop_complete",
  "turn:output_end",
  "turn:phase_changed",
  "turn:retry",
  "turn:started",
  "turn:stop_requested",
  "turn:subagent_settled",
  "turn:suspended",
  "turn:tool",
  "turn:trace"
];

function storeAsRecord(store: ReturnType<typeof harness.getStore>): Record<string, unknown> {
  return store as unknown as Record<string, unknown>;
}

describe("场景 6 · 并发与生命周期", () => {
  it("store 表面契约：84 键 / 19 getters / 99 actions，且覆盖清单与 action 全集可机械对账", () => {
    const store = harness.getStore();
    const record = storeAsRecord(store);
    const storeKeys = Object.keys(record).filter((key) => !key.startsWith("$") && !key.startsWith("_"));
    const stateKeys = Object.keys(store.$state);
    const fnKeys = storeKeys.filter((key) => typeof record[key] === "function");
    const valueKeys = storeKeys.filter((key) => typeof record[key] !== "function");
    const functionGetters = fnKeys.filter((key) => GETTER_NAMES.includes(key));
    const actionKeys = fnKeys.filter((key) => !GETTER_NAMES.includes(key));
    const valueGetters = valueKeys.filter((key) => !stateKeys.includes(key));

    // 状态键：与 fact-map §1 的 84 键（8 域）逐项一致。
    expect([...stateKeys].sort()).toEqual([...STATE_KEYS].sort());
    expect(STATE_KEYS).toHaveLength(84);
    // getter：17 个值式 + 2 个方法式（isSessionDeleting / isSessionRunning）= 19。
    expect([...functionGetters, ...valueGetters].sort()).toEqual([...GETTER_NAMES].sort());
    expect(GETTER_NAMES).toHaveLength(19);
    // action：101（fact-map 记 96；差集 = performHistoryOperation + 2 个子会话动作 + 2 个 Ask/Approval 续轮动作）。
    expect([...actionKeys].sort()).toEqual([...ACTION_NAMES].sort());
    expect(ACTION_NAMES).toHaveLength(102);
    // 覆盖自评的完整性：已覆盖 ∪ 未覆盖 == 全部 action，且两侧不相交。
    const uncoveredNames = UNCOVERED_ACTIONS.map((item) => item.name);
    expect([...COVERED_ACTIONS, ...uncoveredNames].sort()).toEqual([...ACTION_NAMES].sort());
    expect(COVERED_ACTIONS.filter((name) => uncoveredNames.includes(name))).toEqual([]);
    expect(COVERED_ACTIONS).toHaveLength(91);
    expect(uncoveredNames).toHaveLength(11);
    // 每个 action 名字确实可调用（类型面契约，非行为门禁）。
    for (const name of ACTION_NAMES) {
      expect(typeof record[name], `action ${name} 应可调用`).toBe("function");
    }
  });

  it("并发 initializeTurnEvents 幂等：单例 initPromise，16 个监听器只注册一次", async () => {
    const store = harness.getStore();
    const backend = harness.backend();

    await Promise.all([
      store.initializeTurnEvents(),
      store.initializeTurnEvents(),
      store.initializeTurnEvents()
    ]);
    expect(store.eventsReady).toBe(true);
    expect(tauriMocks.mockSafeListen).toHaveBeenCalledTimes(16);
    expect(backend.listenerCount()).toBe(16);
    expect(backend.listenerNames()).toEqual(EXPECTED_LISTENER_NAMES);

    // 已就绪后再次调用：早退，不重复注册。
    await store.initializeTurnEvents();
    expect(tauriMocks.mockSafeListen).toHaveBeenCalledTimes(16);
    expect(backend.unlistenCount).toBe(0);
  });

  it("disposeTurnEvents 在初始化中途被调用：等在飞 init 落定后全量注销，且可重新注册", async () => {
    const store = harness.getStore();
    const backend = harness.backend();

    const release = backend.gateNextListen("turn:delta");
    const initPromise = store.initializeTurnEvents();
    await drainMicrotasks();
    // 中途只登记了 turn:retry 与 turn:started（delta 被 gate 挂起）。
    expect(backend.listenerCount()).toBe(2);

    const disposePromise = store.disposeTurnEvents();
    await drainMicrotasks();
    release();
    await initPromise;
    await disposePromise;

    expect(store.eventsReady).toBe(false);
    expect(backend.listenerCount()).toBe(0);
    expect(backend.unlistenCount).toBe(16);

    // 重新初始化：句柄重新登记，事件可再次驱动（无残留/无重复）。
    await store.initializeTurnEvents();
    expect(store.eventsReady).toBe(true);
    expect(backend.listenerCount()).toBe(16);
    expect(tauriMocks.mockSafeListen).toHaveBeenCalledTimes(32);
  });

  it("delta 风暴 5000 条（固定循环 + 固定毫秒推进）：合并写次数/字符数确定，无丢字/无重复", async () => {
    const store = harness.getStore();
    const backend = harness.backend();
    backend
      .routeValue("resolve_graph_run_submission_plan", { command: "start_graph_run_stream", runId: null })
      .routeValue("start_graph_run_stream", { run: { id: "run-storm" }, turnId: TURN_ID })
      .routeValue("list_sessions", [])
      .routeValue("load_retrieved_context", null);

    store.$patch({ sessionId: SESSION_ID, phase: "idle" });
    store.setDraftMessage("delta 风暴");
    await store.submitTurn();
    await drainMicrotasks();

    backend.emit("turn:started", {
      sessionId: SESSION_ID,
      turnId: TURN_ID,
      kind: "started",
      eventId: "storm-started",
      eventType: "turn.model_call_started",
      sequence: 2,
      emittedAtMs: 1_000,
      phase: "calling_model"
    });

    const DELTA_COUNT = 5_000;
    for (let index = 0; index < DELTA_COUNT; index += 1) {
      backend.emit("turn:delta", {
        sessionId: SESSION_ID,
        turnId: TURN_ID,
        kind: "delta",
        eventId: `storm-delta-${index}`,
        eventType: "turn.output_delta",
        sequence: 10 + index,
        emittedAtMs: 1_000 + index,
        text: "x"
      });
    }
    // 仅剩尾缓冲（5000 % 120 = 80 字符）挂在 120ms 定时器上。
    expect(store.streamDebugDeltaCount).toBe(DELTA_COUNT);
    expect(store.streamDebugTextCharsReceived).toBe(DELTA_COUNT);
    expect(store.messages[1]?.content).toHaveLength(DELTA_COUNT - 80);

    backend.emit("turn:output_end", {
      sessionId: SESSION_ID,
      turnId: TURN_ID,
      kind: "output_end",
      eventId: "storm-output-end",
      eventType: "turn.output_end",
      sequence: 10 + DELTA_COUNT,
      emittedAtMs: 2_000 + DELTA_COUNT,
      text: "x".repeat(DELTA_COUNT),
      outputTokens: 5_000
    });
    expect(store.messages[1]?.content).toBe("x".repeat(DELTA_COUNT));
    // 41 次「攒够 120 字符」的合并写 + output_end 的收尾冲刷 = 42。
    expect(store.streamDebugFlushCount).toBe(42);
    expect(store.streamDebugTextCharsFlushed).toBe(DELTA_COUNT);

    backend.emit("turn:completed", {
      sessionId: SESSION_ID,
      turnId: TURN_ID,
      kind: "completed",
      eventId: "storm-completed",
      eventType: "turn.completed",
      sequence: 11 + DELTA_COUNT,
      emittedAtMs: 3_000 + DELTA_COUNT,
      phase: "completed",
      outputTokens: 5_000
    });
    await drainMicrotasks();
    await advance(200);

    expect(store.phase).toBe("ready");
    expect(store.isSubmitting).toBe(false);
    expect(store.activeTurnId).toBeNull();
    expect(store.messages[1]?.content).toBe("x".repeat(DELTA_COUNT));
    expect(store.messageRevision).toBeNull();
    expect(store.turnTraceHistory[0]?.phase).toBe("completed");
    // 风暴结束后无残留计时器（全部落定或被清理）。
    const record = storeAsRecord(store);
    expect(record.streamFlushTimerId).toBeNull();
    expect(record.submissionWatchdogTimerId).toBeNull();
  });
});

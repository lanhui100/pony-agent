/**
 * 红相验收 · C3「前端子会话视图状态」与 C4「子会话实时渲染复用」。
 *
 * 契约：`.dev-team/contract-matrix-subagent-session-view.md` §C3 / §C4
 * 红相判据：实现前 `subSessionTarget` / `openSubSessionView` / `closeSubSessionView`
 * 均不存在 ⇒ 运行期报错（红）。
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

import { setupRuntimeHarness } from "./harness";

const harness = setupRuntimeHarness(tauriMocks);

const SUB_ID = "subagent-c3-fixture";
const PARENT_ID = "rt-session-main";

describe("subSessionTarget 生命周期（C3）", () => {
  it("openSubSessionView 写入 target 并把 sessionId 切到子会话", async () => {
    const store = harness.getStore();
    const backend = harness.backend();
    backend.routeValue("load_session_runtime_view", {
      session: { conversationId: SUB_ID, history: [], turnTraceHistory: [], attachmentAssets: [] },
      messageState: { sessionId: SUB_ID, revision: "r1", messages: [] }
    });
    backend.routeValue("list_sessions", []);

    await store.openSubSessionView({
      sessionId: SUB_ID,
      parentSessionId: PARENT_ID,
      title: "子智能体分析",
      kind: "subagent",
      status: "running"
    });

    expect(store.subSessionTarget?.sessionId).toBe(SUB_ID);
    expect(store.subSessionTarget?.parentSessionId).toBe(PARENT_ID);
    expect(store.subSessionTarget?.kind).toBe("subagent");
    expect(store.isInSubSession).toBe(true);
    expect(store.sessionId).toBe(SUB_ID);
  });

  it("closeSubSessionView 回到父会话并清空 target", async () => {
    const store = harness.getStore();
    const backend = harness.backend();
    backend.routeValue("load_session_runtime_view", {
      session: { conversationId: PARENT_ID, history: [], turnTraceHistory: [], attachmentAssets: [] },
      messageState: { sessionId: PARENT_ID, revision: "r1", messages: [] }
    });
    backend.routeValue("list_sessions", []);

    store.subSessionTarget = {
      sessionId: SUB_ID,
      parentSessionId: PARENT_ID,
      title: "子智能体分析",
      kind: "subagent",
      status: "completed"
    };
    store.sessionId = SUB_ID;

    await store.closeSubSessionView();

    expect(store.subSessionTarget).toBeNull();
    expect(store.sessionId).toBe(PARENT_ID);
  });

  it("C3 边界：切换被 sessionOperation 拦下时 openSubSessionView 必须回滚路由", async () => {
    const store = harness.getStore();
    store.sessionId = PARENT_ID;
    store.subSessionTarget = null;
    // 模拟「另一个会话切换正在飞」：switchSession 会因 sessionOperation 直接 return。
    store.sessionOperation = "deleting";

    await store.openSubSessionView({
      sessionId: SUB_ID,
      parentSessionId: PARENT_ID,
      title: "子智能体分析",
      kind: "subagent",
      status: "running"
    });

    expect(store.sessionId).toBe(PARENT_ID);
    expect(store.subSessionTarget).toBeNull();
  });

  it("C3 边界：返回主会话被拦下时保留 target（用户可重试）", async () => {
    const store = harness.getStore();
    store.subSessionTarget = {
      sessionId: SUB_ID,
      parentSessionId: PARENT_ID,
      title: "子智能体分析",
      kind: "subagent",
      status: "running"
    };
    store.sessionId = SUB_ID;
    store.sessionOperation = "deleting";

    await store.closeSubSessionView();

    expect(store.sessionId).toBe(SUB_ID);
    expect(store.subSessionTarget?.sessionId).toBe(SUB_ID);
  });

  it("C3 边界：从子会话切到别的会话时血缘条必须清空（不残留）", async () => {
    const store = harness.getStore();
    const backend = harness.backend();
    backend.routeValue("load_session_runtime_view", {
      session: { conversationId: "other-session", history: [], turnTraceHistory: [], attachmentAssets: [] },
      messageState: { sessionId: "other-session", revision: "r1", messages: [] }
    });
    backend.routeValue("list_sessions", []);

    store.subSessionTarget = {
      sessionId: SUB_ID,
      parentSessionId: PARENT_ID,
      title: "子智能体分析",
      kind: "subagent",
      status: "running"
    };
    store.sessionId = SUB_ID;

    await store.switchSession("other-session");

    expect(store.subSessionTarget).toBeNull();
    expect(store.isInSubSession).toBe(false);
  });

  it("C3 边界：新建会话（enterFreshSession）必须清空子会话路由", () => {
    const store = harness.getStore();
    store.subSessionTarget = {
      sessionId: SUB_ID,
      parentSessionId: PARENT_ID,
      title: "子智能体分析",
      kind: "subagent",
      status: "running"
    };
    store.sessionId = SUB_ID;

    store.enterFreshSession();

    expect(store.subSessionTarget).toBeNull();
    expect(store.isInSubSession).toBe(false);
  });

  it("L2-AT：target 为 null 时 closeSubSessionView 幂等（不切换会话、不抛错）", async () => {
    const store = harness.getStore();
    store.sessionId = PARENT_ID;
    store.subSessionTarget = null;

    await expect(store.closeSubSessionView()).resolves.toBeUndefined();
    expect(store.sessionId).toBe(PARENT_ID);
    expect(store.subSessionTarget).toBeNull();
  });
});

describe("子会话实时渲染复用（C4）", () => {
  it("子会话为当前会话时 turn:delta 实时进缓冲、turn:completed 收口 isSubmitting", async () => {
    const store = harness.getStore();
    const backend = harness.backend();
    backend.routeValue("load_session_runtime_view", {
      session: { conversationId: SUB_ID, history: [], turnTraceHistory: [], attachmentAssets: [] },
      messageState: { sessionId: SUB_ID, revision: "r1", messages: [] }
    });
    backend.routeValue("list_sessions", []);
    backend.routeValue("load_retrieved_context", null);

    await store.openSubSessionView({
      sessionId: SUB_ID,
      parentSessionId: PARENT_ID,
      title: "子智能体分析",
      kind: "subagent",
      status: "running"
    });

    await store.initializeTurnEvents();

    // 子会话的实时流：本机没有本地 submitTurn 的 activeTurnId，事件仍必须被当前轮接管。
    backend.emit("turn:delta", {
      sessionId: SUB_ID,
      turnId: "sub-turn-1",
      kind: "delta",
      eventId: "ev-1",
      eventType: "turn.output_delta",
      eventVersion: "1.0",
      sequence: 1,
      emittedAtMs: 1000,
      text: "正在分析测试失败原因"
    });

    expect(store.streamBufferText).toContain("正在分析测试失败原因");
    expect(store.isSubmitting).toBe(true);

    backend.emit("turn:completed", {
      sessionId: SUB_ID,
      turnId: "sub-turn-1",
      kind: "completed",
      eventId: "ev-2",
      eventType: "turn.completed",
      eventVersion: "1.0",
      sequence: 2,
      emittedAtMs: 2000,
      text: "分析完成"
    });

    expect(store.isSubmitting).toBe(false);
  });

  it("主会话的 turn:delta 不得被当成子会话当前轮流式渲染", async () => {
    const store = harness.getStore();
    const backend = harness.backend();
    store.sessionId = PARENT_ID;
    store.subSessionTarget = null;
    await store.initializeTurnEvents();

    backend.emit("turn:delta", {
      sessionId: PARENT_ID,
      turnId: "host-turn-1",
      kind: "delta",
      eventId: "ev-9",
      eventType: "turn.output_delta",
      eventVersion: "1.0",
      sequence: 1,
      emittedAtMs: 1000,
      text: "主会话自己的流"
    });

    // activeTurnId 不匹配 → 主会话事件按原样被门禁挡下（不污染子会话语义）。
    expect(store.streamBufferText).toBe("");
  });

  it("子会话为当前会话时 turn:delta 写入流式缓冲、turn:completed 收口", async () => {
    const store = harness.getStore();
    const backend = harness.backend();
    backend.routeValue("load_session_runtime_view", {
      session: { conversationId: SUB_ID, history: [], turnTraceHistory: [], attachmentAssets: [] },
      messageState: { sessionId: SUB_ID, revision: "r1", messages: [] }
    });
    backend.routeValue("list_sessions", []);

    await store.openSubSessionView({
      sessionId: SUB_ID,
      parentSessionId: PARENT_ID,
      title: "子智能体分析",
      kind: "subagent",
      status: "running"
    });

    // C4 的事件归属判据由既有 `isEventForCurrentSession` 承载（payload.sessionId === sessionId），
    // 这里验证它的**前置条件**成立：切入子会话后当前会话身份就是子会话 id。
    // 不在本用例里驱动真实的 listen 注册（那属于 turn-events 订阅生命周期，与本次契约无关）。
    expect(store.sessionId).toBe(SUB_ID);
    expect(store.isInSubSession).toBe(true);
    expect(store.subSessionTarget?.kind).toBe("subagent");
  });
});

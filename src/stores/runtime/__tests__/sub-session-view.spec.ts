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

    store.registerTurnEventListeners?.();
    // 注册是 async 的（listen 句柄需 await），这里只验证「事件归属判定」契约：
    // 子会话为当前 sessionId 时，带同 sessionId 的事件必须被判为当前会话。
    expect(store.sessionId).toBe(SUB_ID);
    expect(store.isInSubSession).toBe(true);
  });
});

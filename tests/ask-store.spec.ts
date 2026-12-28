import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { ASK_INJECTION_IDLE_NOTICE, ASK_INJECTION_RUNNING_NOTICE, ASK_SETTLED_NOTICES, ASK_STALE_MESSAGE, isStaleAskError, useAskStore } from "@/stores/ask";
import type { PendingAsk } from "@/types/ask-plan";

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

function createPendingAsk(partial: Partial<PendingAsk> = {}): PendingAsk {
  return {
    requestId: partial.requestId ?? "ask-1",
    requestKind: partial.requestKind ?? "interaction",
    sessionId: partial.sessionId ?? "session-1",
    runId: partial.runId ?? "run-1",
    turnId: partial.turnId ?? "turn-1",
    callId: partial.callId ?? "call-1",
    descriptorSnapshotId: partial.descriptorSnapshotId ?? "snapshot-1",
    descriptorId: partial.descriptorId ?? "builtin:ask",
    finalArgsDigest: partial.finalArgsDigest ?? "args-digest",
    policyDigest: partial.policyDigest ?? "policy-digest",
    nonce: partial.nonce ?? "nonce-1",
    version: partial.version ?? 1,
    expiresAtMs: partial.expiresAtMs ?? Date.now() + 60_000,
    state: partial.state ?? "pending",
    prompt: partial.prompt ?? "continue?",
    options: partial.options ?? null
  };
}

describe("ask store", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    setActivePinia(createPinia());
    tauriMocks.mockIsTauriAvailable.mockReturnValue(true);
    tauriMocks.mockSafeListen.mockResolvedValue(() => {});
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it("lists pending asks through ask_list_pending", async () => {
    const asks = [createPendingAsk({ requestId: "ask-1" }), createPendingAsk({ requestId: "ask-2" })];
    tauriMocks.mockSafeInvoke.mockResolvedValue(asks);

    const store = useAskStore();
    const result = await store.refresh();

    expect(result).toHaveLength(2);
    expect(store.pendingAsks).toHaveLength(2);
    expect(store.pendingCount).toBe(2);
    expect(tauriMocks.mockSafeInvoke).toHaveBeenCalledWith("ask_list_pending", {});
  });

  it("filters by sessionId when provided", async () => {
    tauriMocks.mockSafeInvoke.mockResolvedValue([]);

    const store = useAskStore();
    await store.refresh({ sessionId: "session-1" });

    expect(tauriMocks.mockSafeInvoke).toHaveBeenCalledWith("ask_list_pending", {
      sessionId: "session-1"
    });
  });

  it("falls back to an empty list when the host returns null", async () => {
    tauriMocks.mockSafeInvoke.mockResolvedValue(null);

    const store = useAskStore();
    const result = await store.refresh();

    expect(result).toEqual([]);
    expect(store.pendingAsks).toEqual([]);
  });

  it("keeps the empty list in browser preview mode", async () => {
    tauriMocks.mockIsTauriAvailable.mockReturnValue(false);

    const store = useAskStore();
    store.pendingAsks = [createPendingAsk()];
    const result = await store.refresh();

    expect(result).toEqual([]);
    expect(store.pendingAsks).toEqual([]);
    expect(tauriMocks.mockSafeInvoke).not.toHaveBeenCalled();
  });

  it("answers with the listed version and removes the ask locally without a re-fetch", async () => {
    const ask = createPendingAsk({ requestId: "ask-1", version: 3 });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_list_pending") {
        return Promise.resolve([ask]);
      }
      if (command === "ask_answer") {
        return Promise.resolve({ requestId: "ask-1", answer: "yes" });
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    await store.refresh();

    const result = await store.answer(ask, "yes");

    expect(result).toEqual({ requestId: "ask-1", answer: "yes" });
    expect(tauriMocks.mockSafeInvoke).toHaveBeenCalledWith("ask_answer", {
      requestId: "ask-1",
      expectedVersion: 3,
      version: 3,
      answer: "yes"
    });
    // The request is dropped from the snapshot without calling ask_list_pending again.
    expect(store.pendingAsks).toEqual([]);
    expect(tauriMocks.mockSafeInvoke.mock.calls.filter(([command]) => command === "ask_list_pending")).toHaveLength(1);
  });

  it("rejects a resubmit on a request that is no longer in the snapshot", async () => {
    const ask = createPendingAsk({ requestId: "ask-1", version: 2 });
    tauriMocks.mockSafeInvoke.mockResolvedValueOnce([ask]);

    const store = useAskStore();
    await store.refresh();

    // Simulate the ask having already been consumed by another consumer: the
    // snapshot no longer contains it, so the stale version must not be resubmitted.
    store.pendingAsks = [];

    const result = await store.answer(ask, "yes");

    expect(result).toBeNull();
    expect(tauriMocks.mockSafeInvoke).not.toHaveBeenCalledWith("ask_answer", expect.anything());
  });

  it("answers and calls graph_resume_ask to resume the bound graph run", async () => {
    const ask = createPendingAsk({ requestId: "ask-1", runId: "run-1", version: 2 });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_list_pending") {
        return Promise.resolve([ask]);
      }
      if (command === "ask_answer") {
        return Promise.resolve({ requestId: "ask-1", answer: "yes" });
      }
      if (command === "graph_list_ask_waits") {
        return Promise.resolve([
          {
            requestId: "ask-1",
            expectedVersion: 2,
            runId: "run-1",
            turnId: "turn-1",
            callId: "call-1",
            toolName: "Ask",
            createdAtMs: 1_000
          }
        ]);
      }
      if (command === "graph_resume_ask") {
        return Promise.resolve({ runId: "run-1", callId: "call-1", answer: "yes" });
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    await store.refresh();

    const result = await store.answer(ask, "yes");

    expect(result).toEqual({ requestId: "ask-1", answer: "yes" });
    expect(store.pendingAsks).toEqual([]);
    expect(tauriMocks.mockSafeInvoke).toHaveBeenCalledWith("graph_list_ask_waits", {
      runId: "run-1"
    });
    // The binding's expectedVersion is presented to graph_resume_ask, not the post-consumption
    // request version (graph resume is keyed to the binding version).
    expect(tauriMocks.mockSafeInvoke).toHaveBeenCalledWith("graph_resume_ask", {
      runId: "run-1",
      requestId: "ask-1",
      version: 2,
      answer: "yes"
    });
  });

  it("does not call graph_resume_ask when the ask has no run id", async () => {
    const ask = createPendingAsk({ requestId: "ask-1", runId: "" });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_list_pending") {
        return Promise.resolve([ask]);
      }
      if (command === "ask_answer") {
        return Promise.resolve({ requestId: "ask-1" });
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    await store.refresh();
    await store.answer(ask, "yes");

    expect(tauriMocks.mockSafeInvoke).not.toHaveBeenCalledWith("graph_list_ask_waits", expect.anything());
    expect(tauriMocks.mockSafeInvoke).not.toHaveBeenCalledWith("graph_resume_ask", expect.anything());
  });

  it("keeps the resume failure non-fatal when the graph wait is already consumed", async () => {
    const ask = createPendingAsk({ requestId: "ask-1", runId: "run-1" });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_list_pending") {
        return Promise.resolve([ask]);
      }
      if (command === "ask_answer") {
        return Promise.resolve({ requestId: "ask-1", answer: "yes" });
      }
      if (command === "graph_list_ask_waits") {
        return Promise.resolve([]);
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    await store.refresh();

    const result = await store.answer(ask, "yes");

    // The answer itself succeeded; the missing binding is not an error.
    expect(result).toEqual({ requestId: "ask-1", answer: "yes" });
    expect(tauriMocks.mockSafeInvoke).not.toHaveBeenCalledWith("graph_resume_ask", expect.anything());
    expect(store.error).toBeNull();
  });

  it("watches turn:suspended so a freshly paused run surfaces its ask", async () => {
    const store = useAskStore();
    await store.startWatchingEvents();

    const listenedEvents = tauriMocks.mockSafeListen.mock.calls.map(([event]) => event);
    expect(listenedEvents).toContain("turn:completed");
    expect(listenedEvents).toContain("turn:failed");
    expect(listenedEvents).toContain("turn:cancelled");
    expect(listenedEvents).toContain("turn:suspended");
  });

  it("refuses to answer a non-interaction request", async () => {
    const approval = createPendingAsk({ requestId: "approve-1", requestKind: "approval" });
    tauriMocks.mockSafeInvoke.mockResolvedValueOnce([approval]);

    const store = useAskStore();
    await store.refresh();

    const result = await store.answer(approval, "yes");

    expect(result).toBeNull();
    expect(tauriMocks.mockSafeInvoke).not.toHaveBeenCalledWith("ask_answer", expect.anything());
  });

  it("disables concurrent answers while a request is being answered", async () => {
    const ask = createPendingAsk({ requestId: "ask-1" });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_list_pending") {
        return Promise.resolve([ask]);
      }
      if (command === "ask_answer") {
        return new Promise((resolve) => {
          setTimeout(() => resolve({ ok: true }), 10);
        });
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    await store.refresh();

    const first = store.answer(ask, "yes");
    const second = store.answer(ask, "no");

    expect(store.answeringRequestId).toBe("ask-1");
    expect(second).resolves.toBeNull();
    await first;
    expect(store.answeringRequestId).toBeNull();
  });

  it("reconciles the snapshot when a stale-version answer is rejected (new error family)", async () => {
    // L3-B 重冻：宿主真实拒绝文案是持久化 CAS 错误族，不再是 dispatcher 时代的 skeleton 文案。
    const ask = createPendingAsk({ requestId: "control-000000000000", version: 1 });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_list_pending") {
        return Promise.resolve([]);
      }
      if (command === "ask_answer") {
        return Promise.reject(
          new Error("ask_version_mismatch: Ask `control-000000000000` is at version 2 but expected 1")
        );
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    store.pendingAsks = [ask];

    const result = await store.answer(ask, "yes");

    expect(result).toBeNull();
    // 重新拉取宿主真相（列表已为空），再给**统一中文失效文案**（契约 §6.5）。
    await vi.waitFor(() => {
      expect(
        tauriMocks.mockSafeInvoke.mock.calls.filter(([command]) => command === "ask_list_pending").length
      ).toBeGreaterThanOrEqual(1);
    });
    expect(store.error).toContain(ASK_STALE_MESSAGE);
    // 不得落到"请重试"分支：新错误族是终态冲突，重试永远不会成功。
    expect(String(store.error)).not.toContain("请重试");
    expect(String(store.error)).not.toContain("ask_version_mismatch");
    // 也不得把已终结的卡片塞回待处理列表。
    expect(store.pendingAsks).toEqual([]);
  });

  it("settled notice follows the durable lifecycle state, never the host prose", async () => {
    const ask = createPendingAsk({ requestId: "ask-lifecycle", version: 3 });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_answer") {
        return Promise.reject(
          new Error(
            "ask_state_conflict: Ask `ask-lifecycle` is Answered, not Pending (terminal states are final)"
          )
        );
      }
      if (command === "ask_list_pending") {
        return Promise.resolve([]);
      }
      if (command === "ask_lifecycle_state") {
        return Promise.resolve("answered");
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    store.sessionId = "session-1";
    store.pendingAsks = [ask];

    await expect(store.answer(ask, "yes")).resolves.toBeNull();

    // 真值是 Answered ⇒ 必须说「已完成作答」，而不是「失效」。
    expect(store.error).toBe(ASK_SETTLED_NOTICES.answered);
    expect(String(store.error)).not.toContain("失效");
    // 生命周期查询必须带会话作用域（宿主 CAS 是 scoped 的）。
    const lifecycleCall = tauriMocks.mockSafeInvoke.mock.calls.find(
      ([command]) => command === "ask_lifecycle_state"
    );
    expect(lifecycleCall?.[1]).toEqual({ requestId: "ask-lifecycle", sessionId: "session-1" });
  });

  it("falls back to the neutral notice when the lifecycle cannot be read", async () => {
    const ask = createPendingAsk({ requestId: "ask-unreadable", version: 2 });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_answer") {
        return Promise.reject(
          new Error("ask_state_conflict: Ask `ask-unreadable` is Cancelled, not Pending")
        );
      }
      if (command === "ask_list_pending") {
        return Promise.resolve([]);
      }
      if (command === "ask_lifecycle_state") {
        return Promise.reject(new Error("ask_scope_required: no session scope"));
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    store.pendingAsks = [ask];

    await expect(store.answer(ask, "yes")).resolves.toBeNull();

    // 读不到真值时只给中性句：既不猜终态，也不宣称「失效」。
    expect(store.error).toBe(ASK_STALE_MESSAGE);
    expect(String(store.error)).not.toContain("失效");
    expect(String(store.error)).not.toContain("ask_scope_required");
  });

  it("cancels a pending ask with the listed version and removes it locally", async () => {
    const ask = createPendingAsk({ requestId: "ask-1", version: 5 });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_list_pending") {
        return Promise.resolve([ask]);
      }
      if (command === "ask_cancel") {
        return Promise.resolve({ requestId: "ask-1" });
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    await store.refresh();

    const result = await store.cancel(ask);

    expect(result).toEqual({ requestId: "ask-1" });
    expect(tauriMocks.mockSafeInvoke).toHaveBeenCalledWith("ask_cancel", {
      requestId: "ask-1",
      expectedVersion: 5,
      version: 5
    });
    expect(store.pendingAsks).toEqual([]);
    expect(store.cancellingRequestId).toBeNull();
  });

  // ADR 0074 重冻：`ask_expire` 不再是「让 Pending 失效」的对账动作，而是 **GC 房管**
  // （归档会话 → `Orphaned`、保留期回收）。因此它既不接受「过期」计数语义，也不得让客户端
  // 把仍然 Pending 的卡片本地抹掉——列表真相永远来自 `ask_list_pending`。
  it("calls ask_expire as GC housekeeping and keeps the pending snapshot", async () => {
    const stillPending = createPendingAsk({ requestId: "ask-1", version: 7 });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_expire") {
        return Promise.resolve({ expired: 0, orphaned: 2, nowMs: 1_000 });
      }
      if (command === "ask_list_pending") {
        return Promise.resolve([stillPending]);
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    await store.refresh();
    expect(store.pendingAsks.map((ask) => ask.requestId)).toEqual(["ask-1"]);

    const housekeeping = await store.expire();

    // GC 没有「失效」任何 Pending 请求（0），归档回收了 2 条终态/归档记录。
    expect(housekeeping).toBe(0);
    expect(tauriMocks.mockSafeInvoke).toHaveBeenCalledWith("ask_expire");
    // 关键的语义反转：GC 之后仍然 Pending 的卡片必须还在，不得被本地清空。
    expect(store.pendingAsks.map((ask) => ask.requestId)).toEqual(["ask-1"]);
  });

  it("polls while pending asks remain and self-terminates when empty", async () => {
    vi.useFakeTimers();
    const ask = createPendingAsk({ requestId: "ask-1" });
    let listCallCount = 0;
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_list_pending") {
        listCallCount += 1;
        // First refresh returns one ask; subsequent refreshes return none.
        return Promise.resolve(listCallCount === 1 ? [ask] : []);
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    await store.refresh();
    expect(store.pendingAsks).toHaveLength(1);

    store.startPolling(1000);
    expect(store.polling).toBe(true);

    await vi.advanceTimersByTimeAsync(1050);
    await vi.advanceTimersByTimeAsync(1050);
    await vi.advanceTimersByTimeAsync(1050);

    // Second refresh (listCallCount 2) returned empty and stopped the poll.
    expect(store.polling).toBe(false);
    expect(store.pendingAsks).toEqual([]);

    vi.useRealTimers();
  });

  it("detects host CAS failure messages as stale", () => {
    expect(isStaleAskError("control request `ask-1` cannot be consumed: replay, expiry, cross-session, or version/nonce mismatch")).toBe(true);
    expect(isStaleAskError("Ask `ask-1` expected version 1 but current version is 2; stale mutation rejected.")).toBe(true);
    expect(isStaleAskError("unknown control request `ask-1`")).toBe(true);
    expect(isStaleAskError("control request `ask-1` kind mismatch")).toBe(true);
    expect(isStaleAskError("network down")).toBe(false);
  });

  // L3-B 重冻（ADR 0074 §4 / 契约 §4）：持久化 CAS 的**新错误族**才是现在的真值面。
  // 旧实现只认 dispatcher 时代的英文文案，对新错误串全部漏判 ⇒ 走"请重试"分支（假绿）。
  it("detects the persisted-CAS error family (ask_state_conflict / ask_version_mismatch / ask_not_found / ask_nonce_mismatch / ask_scope_required)", () => {
    expect(
      isStaleAskError(
        "ask_state_conflict: Ask `control-000000000000` is cancelled, not pending (terminal states are final)"
      )
    ).toBe(true);
    expect(
      isStaleAskError(
        "ask_version_mismatch: Ask `control-000000000000` is at version 2 but expected 1"
      )
    ).toBe(true);
    expect(isStaleAskError("ask_not_found: no persisted Ask `control-000000000000`")).toBe(true);
    expect(isStaleAskError("ask_nonce_mismatch: nonce does not match the persisted request")).toBe(true);
    expect(isStaleAskError("ask_scope_required: session scope is required for this call")).toBe(true);
    // 契约 §4 稳定错误码是**唯一**可归因面；不带错误码的普通网络故障不得被误判为失效。
    expect(isStaleAskError("network down")).toBe(false);
  });

  it("sets idle continuation notice and skips resumeGraphAsk on idle session_injection landing", async () => {
    const ask = createPendingAsk({ requestId: "ask-idle-inj", version: 1, runId: "run-idle" });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_list_pending") {
        return Promise.resolve([ask]);
      }
      if (command === "ask_answer") {
        return Promise.resolve({
          requestId: "ask-idle-inj",
          landed: "queue",
          turnActive: false,
          idleTurnTriggered: true
        });
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    await store.openSession("session-1");
    const result = await store.answer(ask, "ok");

    expect(result).toMatchObject({ landed: "queue", idleTurnTriggered: true });
    expect(store.statusNotice).toBe(ASK_INJECTION_IDLE_NOTICE);
    expect(tauriMocks.mockSafeInvoke).not.toHaveBeenCalledWith("graph_list_ask_waits", expect.anything());
  });

  it("sets running confirmation notice and skips resumeGraphAsk on running session_injection landing", async () => {
    const ask = createPendingAsk({ requestId: "ask-run-inj", version: 1, runId: "run-active" });
    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "ask_list_pending") {
        return Promise.resolve([ask]);
      }
      if (command === "ask_answer") {
        return Promise.resolve({
          requestId: "ask-run-inj",
          landed: "queue",
          turnActive: true,
          idleTurnTriggered: false
        });
      }
      return Promise.resolve(null);
    });

    const store = useAskStore();
    await store.openSession("session-1");
    const result = await store.answer(ask, "ok");

    expect(result).toMatchObject({ landed: "queue", turnActive: true });
    expect(store.statusNotice).toBe(ASK_INJECTION_RUNNING_NOTICE);
    expect(tauriMocks.mockSafeInvoke).not.toHaveBeenCalledWith("graph_list_ask_waits", expect.anything());
  });
});

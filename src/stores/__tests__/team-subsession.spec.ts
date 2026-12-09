import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";

const invokeMock = vi.fn();

vi.mock("@/lib/tauri", () => ({
  isTauriAvailable: () => true,
  safeInvoke: (...args: unknown[]) => invokeMock(...args),
}));

import { useTeamStore } from "@/stores/team";

describe("useTeamStore subagent runs & sub-session target", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    invokeMock.mockReset();
  });

  it("fetches roster, tasks, and subagent runs scoped to current sessionId", async () => {
    invokeMock.mockImplementation(async (cmd: string, payload?: Record<string, unknown>) => {
      if (cmd === "team_get_roster") {
        expect(payload).toEqual({ sessionId: "sess-host-1" });
        return [
          {
            target: "worker-a",
            name: "Worker A",
            role: "coder",
            status: "running",
            description: "写代码",
            session_id: "teammate-worker-a-1",
          },
        ];
      }
      if (cmd === "team_get_tasks") {
        expect(payload).toEqual({ sessionId: "sess-host-1" });
        return [];
      }
      if (cmd === "team_get_subagent_runs") {
        expect(payload).toEqual({ sessionId: "sess-host-1" });
        return [
          {
            session_id: "subagent-uuid-1",
            description: "分析测试失败",
            status: "running",
            parent_session_id: "sess-host-1",
            started_at_ms: 1700000000000,
            error: null,
          },
        ];
      }
      return [];
    });

    const store = useTeamStore();
    await store.fetchTeamOverview("sess-host-1");

    expect(store.members).toHaveLength(1);
    expect(store.members[0]?.session_id).toBe("teammate-worker-a-1");
    expect(store.subagentRuns).toHaveLength(1);
    expect(store.subagentRuns[0]?.session_id).toBe("subagent-uuid-1");
    expect(store.activeSubagentsCount).toBe(1);
  });

  it("updates activeSubSession status on poll and clears it when switching host session", async () => {
    const store = useTeamStore();
    store.openSubSession({
      sessionId: "subagent-uuid-1",
      title: "分析测试失败",
      kind: "subagent",
      status: "running",
    });

    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "team_get_subagent_runs") {
        return [
          {
            session_id: "subagent-uuid-1",
            description: "分析测试失败",
            status: "completed",
            parent_session_id: "sess-host-1",
            started_at_ms: 1700000000000,
            error: null,
          },
        ];
      }
      return [];
    });

    store.currentSessionId = "sess-host-1";
    await store.fetchTeamOverview();
    expect(store.activeSubSession?.status).toBe("completed");

    await store.fetchTeamOverview("sess-host-2");
    expect(store.activeSubSession).toBeNull();
  });

  it("drops stale out-of-order fetchTeamOverview responses and clears state on null session", async () => {
    let resolveFirst!: (value: unknown) => void;
    const firstPromise = new Promise((resolve) => {
      resolveFirst = resolve;
    });

    invokeMock.mockImplementation((cmd: string, payload?: Record<string, unknown>) => {
      if (payload?.sessionId === "sess-slow") {
        return firstPromise;
      }
      if (cmd === "team_get_subagent_runs" && payload?.sessionId === "sess-fast") {
        return Promise.resolve([
          {
            session_id: "subagent-fast",
            description: "新会话子代理",
            status: "completed",
            parent_session_id: "sess-fast",
            started_at_ms: 1700000000001,
            error: null,
          },
        ]);
      }
      return Promise.resolve([]);
    });

    const store = useTeamStore();
    const slowFetch = store.fetchTeamOverview("sess-slow");
    await store.fetchTeamOverview("sess-fast");
    expect(store.subagentRuns.map((r) => r.session_id)).toEqual(["subagent-fast"]);

    resolveFirst([
      {
        session_id: "subagent-stale",
        description: "过期会话子代理",
        status: "running",
        parent_session_id: "sess-slow",
        started_at_ms: 1700000000000,
        error: null,
      },
    ]);
    await slowFetch;
    expect(store.subagentRuns.map((r) => r.session_id)).toEqual(["subagent-fast"]);

    const callsBeforeNull = invokeMock.mock.calls.length;
    await store.fetchTeamOverview(null);
    expect(store.subagentRuns).toEqual([]);
    expect(store.members).toEqual([]);
    expect(store.activeSubSession).toBeNull();
    expect(invokeMock.mock.calls.length).toBe(callsBeforeNull);
  });

  it("claimTask and completeTask pass sessionId, unwrap { task }, and fail closed without sessionId", async () => {
    const store = useTeamStore();
    store.tasks = [
      {
        task_id: "task-1",
        subject: "修复桌面端",
        description: "desc",
        status: "pending",
        owner: null,
        revision: 1,
        created_at_ms: 1,
        write_scopes: [],
        blocked_by: [],
      },
    ];

    // 无 currentSessionId 时 fail-closed 且不发 invoke
    expect(await store.claimTask("task-1", 1, "worker-a")).toBe(false);
    expect(await store.completeTask("task-1", 1)).toBe(false);
    expect(invokeMock).not.toHaveBeenCalled();

    store.currentSessionId = "sess-host-9";
    invokeMock.mockImplementation(async (cmd: string, payload?: Record<string, unknown>) => {
      if (cmd === "team_claim_task") {
        expect(payload).toEqual({
          sessionId: "sess-host-9",
          taskId: "task-1",
          expectedRevision: 1,
          owner: "worker-a",
        });
        return {
          task: { ...store.tasks[0], status: "in_progress", owner: "worker-a", revision: 2 },
          write_scope_overlap_warnings: [],
        };
      }
      if (cmd === "team_complete_task") {
        expect(payload).toEqual({
          sessionId: "sess-host-9",
          taskId: "task-1",
          expectedRevision: 2,
        });
        return {
          task: { ...store.tasks[0], status: "completed", owner: "worker-a", revision: 3 },
          write_scope_overlap_warnings: [],
        };
      }
      return null;
    });

    expect(await store.claimTask("task-1", 1, "worker-a")).toBe(true);
    expect(store.tasks[0]?.status).toBe("in_progress");
    expect(store.tasks[0]?.owner).toBe("worker-a");
    expect(store.tasks[0]?.revision).toBe(2);

    expect(await store.completeTask("task-1", 2)).toBe(true);
    expect(store.tasks[0]?.status).toBe("completed");
    expect(store.tasks[0]?.revision).toBe(3);
  });
});

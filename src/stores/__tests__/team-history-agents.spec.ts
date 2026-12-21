import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";

import type { HistoryAgentRow } from "@/types/team";

const invokeMock = vi.fn();

vi.mock("@/lib/tauri", () => ({
  isTauriAvailable: () => true,
  safeInvoke: (...args: unknown[]) => invokeMock(...args),
}));

import { useTeamStore } from "@/stores/team";

/** 历史智能体行夹具（`HistoryAgentRow` 形状：camelCase，kind ∈ teammate/subagent/acpDelegate）。 */
const historyFixtureH1: HistoryAgentRow[] = [
  {
    kind: "teammate",
    name: "protocol-agent",
    role: "coder",
    description: "落唯一解析器并跑红相",
    status: "active",
    model: "m-protocol",
    error: null,
    sessionId: null,
  },
  {
    kind: "subagent",
    name: "subagent-ok",
    description: "重派 Lane A 窄范围后端审核",
    status: "completed",
    model: "m-x",
    error: null,
    sessionId: "subagent-ok",
  },
  {
    kind: "acpDelegate",
    name: "antigravity",
    description: "外部 agent 审核 PR",
    status: "completed",
    model: null,
    error: null,
    sessionId: null,
  },
];

const historyFixtureH2: HistoryAgentRow[] = [
  {
    kind: "teammate",
    name: "test-agent",
    role: "tester",
    description: "写红相验收测试",
    status: "completed",
    model: "m-test",
    error: null,
    sessionId: null,
  },
];

/** 历史命令调用记录，便于精确断言调用次数与参数。 */
function historyAgentCalls(): unknown[][] {
  return invokeMock.mock.calls.filter((call) => call[0] === "team_get_history_agents");
}

/**
 * 冲掉挂起微任务链（无任意 sleep）：覆盖 `fetchTeamOverview` 末尾可能以
 * `void this.ensureHistoryAgents(sid)` 非阻塞触发历史拉取的实现形态。
 */
async function flushMicrotasks(): Promise<void> {
  for (let i = 0; i < 16; i += 1) {
    await Promise.resolve();
  }
}

/** live 全空、仅历史命令有数据时的标准 mock。 */
function mockEmptyLiveWithHistory(historyBySession: Record<string, HistoryAgentRow[]>): void {
  invokeMock.mockImplementation(async (cmd: string, payload?: Record<string, unknown>) => {
    if (cmd === "team_get_history_agents") {
      const sessionId = String(payload?.sessionId ?? "");
      return historyBySession[sessionId] ?? [];
    }
    if (
      cmd === "team_get_roster" ||
      cmd === "team_get_tasks" ||
      cmd === "team_get_subagent_runs"
    ) {
      return [];
    }
    return [];
  });
}

describe("useTeamStore 历史会话智能体回填（contract-history-agents-backfill 契约 3）", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    invokeMock.mockReset();
  });

  it("live 全空时调用一次 team_get_history_agents 并写入 historyAgents", async () => {
    mockEmptyLiveWithHistory({ "sess-h1": historyFixtureH1 });
    const store = useTeamStore();

    await store.fetchTeamOverview("sess-h1");
    await flushMicrotasks();

    const calls = historyAgentCalls();
    expect(calls).toHaveLength(1);
    expect(calls[0]?.[1]).toEqual({ sessionId: "sess-h1" });
    expect(store.historyAgents).toEqual(historyFixtureH1);
  });

  it("同一 sessionId 再次 fetchTeamOverview 不重复调用历史命令（幂等）", async () => {
    mockEmptyLiveWithHistory({ "sess-h1": historyFixtureH1 });
    const store = useTeamStore();

    await store.fetchTeamOverview("sess-h1");
    await flushMicrotasks();
    expect(historyAgentCalls()).toHaveLength(1);

    // 同会话再次轮询/刷新：命令次数仍为 1，已有历史行不被清空。
    await store.fetchTeamOverview("sess-h1");
    await flushMicrotasks();

    expect(historyAgentCalls()).toHaveLength(1);
    expect(store.historyAgents).toEqual(historyFixtureH1);
  });

  it("切到另一会话会清空并重新拉取；fetchTeamOverview(null) 清空历史状态", async () => {
    mockEmptyLiveWithHistory({
      "sess-h1": historyFixtureH1,
      "sess-h2": historyFixtureH2,
    });
    const store = useTeamStore();

    await store.fetchTeamOverview("sess-h1");
    await flushMicrotasks();
    expect(store.historyAgents).toEqual(historyFixtureH1);
    expect(historyAgentCalls()).toHaveLength(1);

    // 切会话：旧历史被清空后按新 sessionId 重新拉取。
    await store.fetchTeamOverview("sess-h2");
    await flushMicrotasks();
    const callsAfterSwitch = historyAgentCalls();
    expect(callsAfterSwitch).toHaveLength(2);
    expect(callsAfterSwitch[1]?.[1]).toEqual({ sessionId: "sess-h2" });
    expect(store.historyAgents).toEqual(historyFixtureH2);
    expect(store.historyAgentsSessionId).toBe("sess-h2");

    // 清空会话：历史行与已拉取会话标记都必须归零，且不得再发历史命令。
    await store.fetchTeamOverview(null);
    await flushMicrotasks();
    expect(store.historyAgents).toEqual([]);
    expect(store.historyAgentsSessionId).toBeNull();
    expect(historyAgentCalls()).toHaveLength(2);
  });

  it("live 名册含非 lead 成员时不调用历史命令", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "team_get_roster") {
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
      if (cmd === "team_get_tasks" || cmd === "team_get_subagent_runs") {
        return [];
      }
      if (cmd === "team_get_history_agents") {
        return historyFixtureH1;
      }
      return [];
    });
    const store = useTeamStore();

    await store.fetchTeamOverview("sess-live");
    await flushMicrotasks();

    expect(historyAgentCalls()).toHaveLength(0);
    expect(store.historyAgents).toEqual([]);
  });

  it("live 子智能体运行表非空时不调用历史命令", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "team_get_subagent_runs") {
        return [
          {
            session_id: "subagent-live-1",
            description: "live 子代理",
            status: "running",
            parent_session_id: "sess-live",
            started_at_ms: 1700000000000,
            error: null,
          },
        ];
      }
      if (cmd === "team_get_roster" || cmd === "team_get_tasks") {
        return [];
      }
      if (cmd === "team_get_history_agents") {
        return historyFixtureH1;
      }
      return [];
    });
    const store = useTeamStore();

    await store.fetchTeamOverview("sess-live");
    await flushMicrotasks();

    expect(historyAgentCalls()).toHaveLength(0);
    expect(store.historyAgents).toEqual([]);
  });

  it("名册只含宿主 lead 伪成员时仍视为 live 为空，允许拉取历史", async () => {
    invokeMock.mockImplementation(async (cmd: string) => {
      if (cmd === "team_get_roster") {
        return [
          {
            target: "lead",
            name: "Lead",
            role: "lead",
            status: "running",
            description: "宿主",
            session_id: "sess-lead-only",
          },
        ];
      }
      if (cmd === "team_get_subagent_runs" || cmd === "team_get_tasks") {
        return [];
      }
      if (cmd === "team_get_history_agents") {
        return historyFixtureH2;
      }
      return [];
    });
    const store = useTeamStore();

    await store.fetchTeamOverview("sess-lead-only");
    await flushMicrotasks();

    const calls = historyAgentCalls();
    expect(calls).toHaveLength(1);
    expect(calls[0]?.[1]).toEqual({ sessionId: "sess-lead-only" });
    expect(store.historyAgents).toEqual(historyFixtureH2);
  });
});

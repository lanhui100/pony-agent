import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";

const invokeMock = vi.fn();

vi.mock("@/lib/tauri", () => ({
  isTauriAvailable: () => true,
  safeInvoke: (...args: unknown[]) => invokeMock(...args),
}));

import { useJobsStore } from "@/stores/jobs";

describe("useJobsStore", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    invokeMock.mockReset();
  });

  it("fetches jobs scoped to currentSessionId and tracks running/failed counts", async () => {
    invokeMock.mockImplementation(async (cmd: string, payload?: Record<string, unknown>) => {
      if (cmd === "job_list") {
        expect(payload).toEqual({ sessionId: "sess-a" });
        return [
          {
            job_id: "job-1",
            command: "cargo test",
            status: "running",
            pid: 1234,
            started_at: 1700000000,
            kind: "owned",
            description: "运行测试",
          },
          {
            job_id: "job-2",
            command: "exit 1",
            status: "failed",
            pid: 1235,
            started_at: 1700000010,
            kind: "promoted",
            description: null,
          },
        ];
      }
      return [];
    });

    const store = useJobsStore();
    await store.fetchJobs("sess-a");
    expect(store.jobs).toHaveLength(2);
    expect(store.runningCount).toBe(1);
    expect(store.failedCount).toBe(1);

    store.openJobDetail("job-1");
    expect(store.activeJob?.job_id).toBe("job-1");
  });

  it("drops stale out-of-order job_list responses and resets on null session", async () => {
    let resolveSlow!: (value: unknown) => void;
    const slowPromise = new Promise((resolve) => {
      resolveSlow = resolve;
    });

    invokeMock.mockImplementation((cmd: string, payload?: Record<string, unknown>) => {
      if (cmd === "job_list" && payload?.sessionId === "sess-slow") {
        return slowPromise;
      }
      if (cmd === "job_list" && payload?.sessionId === "sess-fast") {
        return Promise.resolve([
          {
            job_id: "job-fast",
            command: "echo fast",
            status: "completed",
            pid: 200,
            started_at: 1700000020,
            kind: "owned",
          },
        ]);
      }
      return Promise.resolve([]);
    });

    const store = useJobsStore();
    const slowReq = store.fetchJobs("sess-slow");
    await store.fetchJobs("sess-fast");
    expect(store.jobs.map((j) => j.job_id)).toEqual(["job-fast"]);

    resolveSlow([
      {
        job_id: "job-stale",
        command: "echo stale",
        status: "running",
        pid: 100,
        started_at: 1700000000,
        kind: "owned",
      },
    ]);
    await slowReq;
    expect(store.jobs.map((j) => j.job_id)).toEqual(["job-fast"]);

    store.openJobDetail("job-fast");
    const callsBeforeNull = invokeMock.mock.calls.length;
    await store.fetchJobs(null);
    expect(store.jobs).toEqual([]);
    expect(store.activeJobId).toBeNull();
    expect(invokeMock.mock.calls.length).toBe(callsBeforeNull);
  });

  it("kills job with session scope and refreshes job list", async () => {
    invokeMock.mockImplementation(async (cmd: string, payload?: Record<string, unknown>) => {
      if (cmd === "job_kill") {
        expect(payload).toEqual({
          sessionId: "sess-a",
          jobId: "job-1",
          reason: "用户从桌面端终止后台任务",
        });
        return { job_id: "job-1", killed: true };
      }
      if (cmd === "job_list") {
        return [
          {
            job_id: "job-1",
            command: "sleep 60",
            status: "killed",
            pid: 1234,
            started_at: 1700000000,
            kind: "owned",
          },
        ];
      }
      return [];
    });

    const store = useJobsStore();
    store.currentSessionId = "sess-a";
    const ok = await store.killJob("job-1");
    expect(ok).toBe(true);
    expect(store.jobs[0]?.status).toBe("killed");
  });

  it("does not revert currentSessionId or pollute state if session switches during killJob", async () => {
    let resolveKill!: (value: unknown) => void;
    const killPromise = new Promise((resolve) => {
      resolveKill = resolve;
    });

    invokeMock.mockImplementation((cmd: string, payload?: Record<string, unknown>) => {
      if (cmd === "job_kill") {
        return killPromise;
      }
      if (cmd === "job_list" && payload?.sessionId === "sess-b") {
        return Promise.resolve([
          {
            job_id: "job-b",
            command: "echo b",
            status: "running",
            pid: 2,
            started_at: 1700000002,
            kind: "owned",
          },
        ]);
      }
      return Promise.resolve([]);
    });

    const store = useJobsStore();
    store.currentSessionId = "sess-a";
    const pendingKill = store.killJob("job-a");

    // kill 飞行途中用户切到会话 B
    await store.fetchJobs("sess-b");
    expect(store.currentSessionId).toBe("sess-b");
    expect(store.jobs.map((j) => j.job_id)).toEqual(["job-b"]);

    // 旧会话的 kill 返回后绝不能回切 sess-a 或覆盖 sess-b 的任务列表
    resolveKill({ job_id: "job-a", killed: true });
    const killed = await pendingKill;
    expect(killed).toBe(true);
    expect(store.currentSessionId).toBe("sess-b");
    expect(store.jobs.map((j) => j.job_id)).toEqual(["job-b"]);
  });
});

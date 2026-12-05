import { defineStore } from "pinia";
import { isTauriAvailable, safeInvoke } from "@/lib/tauri";
import type { BackgroundJobItem, JobKillResponse, JobOutputResponse } from "@/types/jobs";

interface JobsState {
  currentSessionId: string | null;
  jobs: BackgroundJobItem[];
  activeJobId: string | null;
  loading: boolean;
  error: string | null;
}

const JOBS_POLL_INTERVAL_MS = 2_000;
let jobsPollTimer: ReturnType<typeof setInterval> | null = null;
let jobsPollRefCount = 0;
let jobsRequestSeq = 0;

export function isJobStatusRunning(status?: string | null): boolean {
  return (status ?? "").trim().toLowerCase() === "running";
}

export function isJobStatusFailed(status?: string | null): boolean {
  const s = (status ?? "").trim().toLowerCase();
  if (!s) return false;
  return (
    s !== "running" &&
    s !== "completed" &&
    s !== "complete" &&
    s !== "done" &&
    s !== "exited" &&
    s !== "killed" &&
    s !== "canceled" &&
    s !== "cancelled" &&
    s !== "stopped"
  );
}

export const useJobsStore = defineStore("jobs", {
  state: (): JobsState => ({
    currentSessionId: null,
    jobs: [],
    activeJobId: null,
    loading: false,
    error: null,
  }),
  getters: {
    runningCount(state): number {
      return state.jobs.filter((j) => isJobStatusRunning(j.status)).length;
    },
    failedCount(state): number {
      return state.jobs.filter((j) => isJobStatusFailed(j.status)).length;
    },
    activeJob(state): BackgroundJobItem | null {
      if (!state.activeJobId) return null;
      return state.jobs.find((j) => j.job_id === state.activeJobId) ?? null;
    },
  },
  actions: {
    openJobDetail(jobId: string): void {
      const normalized = jobId.trim();
      if (!normalized) return;
      this.activeJobId = normalized;
    },

    closeJobDetail(): void {
      this.activeJobId = null;
    },

    startPolling(): void {
      jobsPollRefCount += 1;
      if (jobsPollTimer !== null) return;
      jobsPollTimer = setInterval(() => {
        void this.fetchJobs(this.currentSessionId);
      }, JOBS_POLL_INTERVAL_MS);
    },

    stopPolling(): void {
      jobsPollRefCount = Math.max(0, jobsPollRefCount - 1);
      if (jobsPollRefCount > 0 || jobsPollTimer === null) return;
      clearInterval(jobsPollTimer);
      jobsPollTimer = null;
    },

    async fetchJobs(sessionId?: string | null): Promise<void> {
      if (sessionId !== undefined) {
        const normalized = sessionId?.trim() || null;
        if (normalized !== this.currentSessionId) {
          this.currentSessionId = normalized;
          this.jobs = [];
          this.activeJobId = null;
          this.error = null;
        }
      }
      const sid = this.currentSessionId;
      const seq = ++jobsRequestSeq;
      if (!sid) {
        this.jobs = [];
        this.activeJobId = null;
        this.loading = false;
        return;
      }
      if (!isTauriAvailable()) {
        return;
      }
      this.loading = true;
      this.error = null;
      try {
        const res = await safeInvoke<BackgroundJobItem[]>("job_list", { sessionId: sid });
        if (seq !== jobsRequestSeq || sid !== this.currentSessionId) {
          return;
        }
        if (Array.isArray(res)) {
          this.jobs = res;
          if (this.activeJobId && !res.some((j) => j.job_id === this.activeJobId)) {
            this.activeJobId = null;
          }
        }
      } catch (err) {
        if (seq === jobsRequestSeq && sid === this.currentSessionId) {
          this.error = String(err);
        }
      } finally {
        if (seq === jobsRequestSeq) {
          this.loading = false;
        }
      }
    },

    async fetchJobOutput(
      sessionId: string,
      jobId: string,
      offset: number
    ): Promise<JobOutputResponse | null> {
      if (!isTauriAvailable()) return null;
      return await safeInvoke<JobOutputResponse>("job_output", {
        sessionId,
        jobId,
        offset,
      });
    },

    async killJob(jobId: string, reason?: string): Promise<boolean> {
      const sid = this.currentSessionId;
      if (!sid || !isTauriAvailable()) return false;
      try {
        const res = await safeInvoke<JobKillResponse>("job_kill", {
          sessionId: sid,
          jobId,
          reason: reason ?? "用户从桌面端终止后台任务",
        });
        // P0 守卫：kill 飞行期间若用户已切换主会话，绝不回切旧会话或覆盖新会话状态。
        if (this.currentSessionId === sid) {
          await this.fetchJobs(sid);
        }
        return Boolean(res?.killed);
      } catch (err) {
        if (this.currentSessionId === sid) {
          this.error = String(err);
        }
        return false;
      }
    },
  },
});

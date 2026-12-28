import { defineStore } from "pinia";
import { isTauriAvailable, safeInvoke } from "@/lib/tauri";
import type { SessionRuntimeView } from "@/types/runtime";
import { setTeamSubSessionOpen } from "@/stores/runtime/subagent-settlement-policy";
import type {
  HistoryAgentRow,
  SubagentRunItem,
  TeammateMember,
  TeamTaskItem,
} from "@/types/team";

export type TeamSortMode = "created" | "progress";

export interface ActiveSubSessionTarget {
  sessionId: string;
  title: string;
  kind: "teammate" | "subagent";
  status: string;
}

interface TeamState {
  currentSessionId: string | null;
  members: TeammateMember[];
  subagentRuns: SubagentRunItem[];
  tasks: TeamTaskItem[];
  /** 历史会话只读智能体行（不可进入、不可发送；仅 live 全空时由 ensureHistoryAgents 幂等拉取一次）。 */
  historyAgents: HistoryAgentRow[];
  /** 已为哪个会话拉过历史智能体行（幂等守卫与切会话清空判据）。 */
  historyAgentsSessionId: string | null;
  activeSubSession: ActiveSubSessionTarget | null;
  loading: boolean;
  error: string | null;
  sortMode: TeamSortMode;
}

function compareByCreatedAt(left: TeamTaskItem, right: TeamTaskItem): number {
  if (left.created_at_ms !== right.created_at_ms) {
    return left.created_at_ms - right.created_at_ms;
  }
  return left.task_id < right.task_id ? -1 : left.task_id > right.task_id ? 1 : 0;
}

const PROGRESS_GROUP_ORDER: Record<TeamTaskItem["status"], number> = {
  in_progress: 0,
  pending: 1,
  completed: 2,
  deleted: 3,
};

// 团队面板是「拉取式」可视化（后端无事件流）：面板挂载期间按固定间隔刷新，
// 引用计数保证多个面板共用同一个定时器，卸载时全部释放。
const TEAM_POLL_INTERVAL_MS = 2_000;
let teamPollTimer: ReturnType<typeof setInterval> | null = null;
let teamPollRefCount = 0;
let overviewRequestSeq = 0;

export const useTeamStore = defineStore("team", {
  state: (): TeamState => ({
    currentSessionId: null,
    members: [],
    subagentRuns: [],
    tasks: [],
    historyAgents: [],
    historyAgentsSessionId: null,
    activeSubSession: null,
    loading: false,
    error: null,
    sortMode: "created",
  }),
  getters: {
    activeMembersCount(state): number {
      return state.members.filter((m) => m.status === "running" || m.status === "active").length;
    },
    activeSubagentsCount(state): number {
      return state.subagentRuns.filter(
        (r) => r.status === "running" || r.status === "waiting_approval"
      ).length;
    },
    pendingTasksCount(state): number {
      return state.tasks.filter((t) => t.status === "pending").length;
    },
    inProgressTasksCount(state): number {
      return state.tasks.filter((t) => t.status === "in_progress").length;
    },
    completedTasksCount(state): number {
      return state.tasks.filter((t) => t.status === "completed").length;
    },
    sortedTasks(state): TeamTaskItem[] {
      const visible = state.tasks.filter((t) => t.status !== "deleted");
      if (state.sortMode === "progress") {
        return visible.slice().sort((left, right) => {
          const groupDelta =
            PROGRESS_GROUP_ORDER[left.status] - PROGRESS_GROUP_ORDER[right.status];
          if (groupDelta !== 0) return groupDelta;
          return compareByCreatedAt(left, right);
        });
      }
      return visible.slice().sort(compareByCreatedAt);
    },
  },
  actions: {
    setSortMode(mode: TeamSortMode): void {
      this.sortMode = mode;
    },

    openSubSession(target: ActiveSubSessionTarget): void {
      this.activeSubSession = target;
      setTeamSubSessionOpen(true);
    },

    closeSubSession(): void {
      this.activeSubSession = null;
      setTeamSubSessionOpen(false);
    },

    async fetchSubSessionView(sessionId: string): Promise<SessionRuntimeView | null> {
      if (!isTauriAvailable()) return null;
      return await safeInvoke<SessionRuntimeView>("load_session_runtime_view", {
        turnId: null,
        sessionId,
        runId: null,
      });
    },

    /// 面板挂载期间启动轮询（引用计数，多面板共用同一 timer）。
    startPolling(): void {
      teamPollRefCount += 1;
      if (teamPollTimer !== null) return;
      teamPollTimer = setInterval(() => {
        void this.fetchTeamOverview(this.currentSessionId);
      }, TEAM_POLL_INTERVAL_MS);
    },

    /// 面板卸载时释放一次引用；归零后停止轮询。
    stopPolling(): void {
      teamPollRefCount = Math.max(0, teamPollRefCount - 1);
      if (teamPollRefCount > 0 || teamPollTimer === null) return;
      clearInterval(teamPollTimer);
      teamPollTimer = null;
    },

    async fetchTeamOverview(sessionId?: string | null): Promise<void> {
      if (sessionId !== undefined) {
        const normalized = sessionId?.trim() || null;
        if (normalized !== this.currentSessionId) {
          this.currentSessionId = normalized;
          this.members = [];
          this.tasks = [];
          this.subagentRuns = [];
          this.historyAgents = [];
          this.historyAgentsSessionId = null;
          this.activeSubSession = null;
          setTeamSubSessionOpen(false);
          this.error = null;
        }
      }
      const sid = this.currentSessionId;
      const seq = ++overviewRequestSeq;
      if (!sid) {
        this.members = [];
        this.tasks = [];
        this.subagentRuns = [];
        this.historyAgents = [];
        this.historyAgentsSessionId = null;
        this.activeSubSession = null;
        setTeamSubSessionOpen(false);
        this.loading = false;
        return;
      }
      if (!isTauriAvailable()) {
        return;
      }
      this.loading = true;
      this.error = null;
      try {
        const [membersRes, tasksRes, subagentsRes] = await Promise.all([
          safeInvoke<TeammateMember[]>("team_get_roster", { sessionId: sid }),
          safeInvoke<TeamTaskItem[]>("team_get_tasks", { sessionId: sid }),
          safeInvoke<SubagentRunItem[]>("team_get_subagent_runs", { sessionId: sid }),
        ]);
        // 防乱序竞态：切会话或并发轮询时丢弃过期响应，绝不串写新会话状态。
        if (seq !== overviewRequestSeq || sid !== this.currentSessionId) {
          return;
        }
        if (Array.isArray(membersRes)) {
          this.members = membersRes;
        }
        if (Array.isArray(tasksRes)) {
          this.tasks = tasksRes;
        }
        if (Array.isArray(subagentsRes)) {
          this.subagentRuns = subagentsRes;
        }
        // 历史会话兜底：live 全空时非阻塞幂等拉一次历史智能体行（不进 2s 轮询）。
        void this.ensureHistoryAgents(sid);
        // 若当前正打开某子会话抽屉，同步刷新其状态标签（例如 running -> completed）。
        if (this.activeSubSession) {
          const activeId = this.activeSubSession.sessionId;
          if (this.activeSubSession.kind === "subagent") {
            const matched = this.subagentRuns.find((r) => r.session_id === activeId);
            if (matched) {
              this.activeSubSession = { ...this.activeSubSession, status: matched.status };
            }
          } else {
            const matched = this.members.find((m) => m.session_id === activeId);
            if (matched) {
              this.activeSubSession = { ...this.activeSubSession, status: matched.status };
            }
          }
        } else if (seq === overviewRequestSeq && sid === this.currentSessionId) {
          void Promise.all([
            import("@/stores/runtime"),
            import("@/stores/runtime/subagent-settlement"),
          ]).then(([{ useRuntimeStore }, { drainIdleSubagentSettlements }]) => {
            if (seq !== overviewRequestSeq || sid !== this.currentSessionId || this.activeSubSession) {
              return;
            }
            const runtimeStore = useRuntimeStore();
            if (runtimeStore.sessionId?.trim() === sid) {
              void drainIdleSubagentSettlements(runtimeStore, { hasActiveSubSession: false });
            }
          }).catch(() => {});
        }
      } catch (err) {
        if (seq === overviewRequestSeq && sid === this.currentSessionId) {
          this.error = String(err);
        }
      } finally {
        if (seq === overviewRequestSeq) {
          this.loading = false;
        }
      }
    },

    /**
     * 契约 3：历史会话只读智能体行的幂等拉取（仅 live 全空才拉）。
     *
     * 幂等：同一 sessionId 只**成功**拉一次（由 `historyAgentsSessionId` 守卫）；
     * 失败必须回退守卫（`historyAgentsSessionId = null`），否则一次瞬时失败会让该会话
     * 在后续每次 `fetchTeamOverview` 都被守卫挡掉、永久不再重试（L3-ADVISORY 实测）。
     * 仅在 `members`（过滤 lead 后）与 `subagentRuns` 皆空时调用 `team_get_history_agents`；
     * 会话切换时由 `fetchTeamOverview` 一并清空，允许重新拉取；不得进入 2s 轮询。
     */
    async ensureHistoryAgents(sessionId: string): Promise<void> {
      const sid = sessionId?.trim();
      if (!sid) return;
      if (this.historyAgentsSessionId === sid) return;
      const liveTeammates = this.members.filter((m) => m.target !== "lead");
      if (liveTeammates.length > 0 || this.subagentRuns.length > 0) return;
      if (!isTauriAvailable()) return;
      this.historyAgentsSessionId = sid;
      try {
        const rows = await safeInvoke<HistoryAgentRow[]>("team_get_history_agents", {
          sessionId: sid,
        });
        if (this.historyAgentsSessionId !== sid) return;
        this.historyAgents = Array.isArray(rows) ? rows : [];
      } catch (error) {
        // 失败回退守卫：只让「成功」占用幂等位，瞬时失败仍可在下一轮轮询重试。
        if (this.historyAgentsSessionId === sid) {
          this.historyAgentsSessionId = null;
        }
        console.warn("Failed to load history agents for session:", error);
      }
    },

    /**
     * 契约 C5：中断一个**子智能体**（按子会话 id 精确取消）。
     *
     * 为什么不能复用运行时 `stopTurn()`：子代理跑在独立的 ExecutionControlRegistry 里，
     * 宿主的 `stop_turn` / `stop_graph_run` 找不到它的 turnId（评审 P1
     * `subsession-stop-targets-host-registry`）。core 的 `interrupt_agent` 会按
     * `session_id` 命中 subagent run 并 `cancel_session`，是唯一起作用的路径。
     */
    async interruptSubAgent(
      hostSessionId: string | null | undefined,
      subAgentSessionId: string
    ): Promise<boolean> {
      const sid = hostSessionId?.trim() || this.currentSessionId?.trim() || "";
      if (!sid || !subAgentSessionId.trim()) {
        this.error = "缺少宿主会话或子会话 id，无法停止子智能体";
        return false;
      }
      if (!isTauriAvailable()) return false;
      try {
        await safeInvoke("team_interrupt_agent", {
          sessionId: sid,
          target: subAgentSessionId.trim(),
          reason: "用户在主视图停止子智能体",
        });
        return true;
      } catch (err) {
        this.error = String(err);
        return false;
      }
    },

    /**
     * 契约 C5/C7：向队友投递一条消息（宿主归属校验 fail-closed 在 core，这里只透传）。
     *
     * 为什么放 store：前端分层契约禁止组件直调 IPC（`scripts/check-frontend-layering.mjs`）。
     * `hostSessionId` 由调用方显式传入 —— 处于子会话视图时 `runtimeStore.sessionId` 是子会话 id，
     * 不能拿它当宿主（否则 core 的归属校验会拒，或更糟：投到错的会话）。
     */
    async sendTeammateMessage(
      hostSessionId: string | null | undefined,
      target: string,
      message: string
    ): Promise<boolean> {
      const sid = hostSessionId?.trim() || this.currentSessionId?.trim() || "";
      if (!sid) {
        this.error = "缺少宿主会话，无法投递消息";
        return false;
      }
      if (!isTauriAvailable()) return false;
      try {
        await safeInvoke("team_send_message", {
          sessionId: sid,
          target,
          message,
        });
        return true;
      } catch (err) {
        this.error = String(err);
        return false;
      }
    },

    async claimTask(taskId: string, expectedRevision: number, owner: string): Promise<boolean> {
      const sid = this.currentSessionId;
      if (!sid) return false;
      if (!isTauriAvailable()) return false;
      try {
        const res = await safeInvoke<
          TeamTaskItem | { task: TeamTaskItem; write_scope_overlap_warnings?: string[] }
        >("team_claim_task", {
          sessionId: sid,
          taskId,
          expectedRevision,
          owner,
        });
        const updated = res && "task" in res ? res.task : res;
        if (updated) {
          const idx = this.tasks.findIndex((t) => t.task_id === taskId);
          if (idx !== -1) {
            this.tasks[idx] = updated;
          }
          return true;
        }
      } catch (err) {
        this.error = String(err);
      }
      return false;
    },

    async completeTask(taskId: string, expectedRevision: number): Promise<boolean> {
      const sid = this.currentSessionId;
      if (!sid) return false;
      if (!isTauriAvailable()) return false;
      try {
        const res = await safeInvoke<
          TeamTaskItem | { task: TeamTaskItem; write_scope_overlap_warnings?: string[] }
        >("team_complete_task", {
          sessionId: sid,
          taskId,
          expectedRevision,
        });
        const updated = res && "task" in res ? res.task : res;
        if (updated) {
          const idx = this.tasks.findIndex((t) => t.task_id === taskId);
          if (idx !== -1) {
            this.tasks[idx] = updated;
          }
          return true;
        }
      } catch (err) {
        this.error = String(err);
      }
      return false;
    },
  },
});

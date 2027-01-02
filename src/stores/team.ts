import { defineStore } from "pinia";
import { isTauriAvailable, safeInvoke, safeListen } from "@/lib/tauri";
import { resolveAgentRuntimeStatus } from "@/lib/runtime/status";
import type {
  RuntimePhase,
  SessionRuntimeView,
  ToolActivity,
  TurnStreamEvent,
} from "@/types/runtime";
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

export interface LiveAgentActivitySnapshot {
  status?: string;
  lastCompletedMessage?: string | null;
  runtimeStatusText?: string | null;
  finalAgentMessage?: string | null;
  error?: string | null;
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
  /** 实时子会话活动快照（按子会话 session_id 索引，切会话时清空）。 */
  liveActivityBySessionId: Record<string, LiveAgentActivitySnapshot>;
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

const TEAM_TURN_EVENTS = [
  "turn:started",
  "turn:trace",
  "turn:tool",
  "turn:delta",
  "turn:completed",
  "turn:failed",
  "turn:cancelled",
  "turn:suspended",
] as const;

type TeamTurnEventName = (typeof TEAM_TURN_EVENTS)[number];

const KNOWN_RUNTIME_PHASES = new Set<string>([
  "idle",
  "connecting",
  "calling_model",
  "calling_tool",
  "waiting_user",
  "stopping",
  "completed",
  "failed",
  "cancelled",
]);

function getToolDisplayName(tool: ToolActivity): string {
  return (
    tool.displayNameZh?.trim() ||
    tool.canonicalToolName?.trim() ||
    tool.name?.trim() ||
    ""
  ).trim();
}

function formatRuntimeToolDetail(status: { label: string; detail?: string }): string {
  const detail = status.detail?.trim();
  return detail ? `${status.label} ${detail}` : status.label;
}

function isCompletedOrFailedToolStatus(status: string): boolean {
  return (
    status === "completed" ||
    status === "failed" ||
    status === "done" ||
    status === "error" ||
    status === "ok"
  );
}

function extractLastCompletedToolMessage(toolActivities?: ToolActivity[] | null): string | null {
  if (!Array.isArray(toolActivities) || toolActivities.length === 0) {
    return null;
  }
  for (let i = toolActivities.length - 1; i >= 0; i -= 1) {
    const tool = toolActivities[i];
    if (!tool || !isCompletedOrFailedToolStatus(tool.status)) continue;
    const displayName = getToolDisplayName(tool);
    const desc = tool.description?.trim() || "";
    if (displayName && desc && desc !== displayName) {
      return `${displayName}: ${desc}`;
    }
    if (displayName || desc) {
      return displayName || desc;
    }
  }
  return null;
}

function normalizeRuntimePhase(
  phase: RuntimePhase | string | null | undefined,
  eventName: TeamTurnEventName
): RuntimePhase {
  if (eventName === "turn:suspended") {
    return "waiting_user";
  }
  if (typeof phase === "string" && KNOWN_RUNTIME_PHASES.has(phase)) {
    return phase as RuntimePhase;
  }
  return eventName === "turn:tool" ? "calling_tool" : "calling_model";
}

// 团队面板轮询与事件监听引用计数：多面板共用同一个 timer 和一组事件监听器，卸载归零时释放。
const TEAM_POLL_INTERVAL_MS = 2_000;
let teamPollTimer: ReturnType<typeof setInterval> | null = null;
let teamPollRefCount = 0;
let teamEventRefCount = 0;
let teamEventEpoch = 0;
let teamEventUnlisteners: Array<() => void> = [];
let teamEventInitPromise: Promise<void> | null = null;
let overviewRequestSeq = 0;

function cleanupTeamEventListeners(): void {
  const unlisteners = teamEventUnlisteners;
  teamEventUnlisteners = [];
  for (const unlisten of unlisteners) {
    try {
      unlisten();
    } catch {
      // 忽略卸载期重复清理错误
    }
  }
}

export const useTeamStore = defineStore("team", {
  state: (): TeamState => ({
    currentSessionId: null,
    members: [],
    subagentRuns: [],
    tasks: [],
    historyAgents: [],
    historyAgentsSessionId: null,
    liveActivityBySessionId: {},
    activeSubSession: null,
    loading: false,
    error: null,
    sortMode: "created",
  }),
  getters: {
    activeMembersCount(state): number {
      return state.members.filter((m) => m.status === "running" && m.is_driving !== false).length;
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

    applyTurnStreamEvent(eventName: TeamTurnEventName, payload: TurnStreamEvent): void {
      const sid = payload.sessionId?.trim();
      if (!sid) return;
      const matchesKnownSession =
        this.members.some((m) => m.session_id === sid) ||
        this.subagentRuns.some((r) => r.session_id === sid);
      if (!matchesKnownSession) return;

      const prev = this.liveActivityBySessionId[sid] ?? {};
      const completedToolMsg = extractLastCompletedToolMessage(payload.toolActivities);
      const lastCompletedMessage = completedToolMsg ?? prev.lastCompletedMessage ?? null;

      // 严禁把 reasoningContent / 思考内容写入 lastCompletedMessage 或 finalAgentMessage。
      if (eventName === "turn:completed") {
        const finalText = payload.text?.trim();
        this.liveActivityBySessionId[sid] = {
          status: "completed",
          lastCompletedMessage,
          runtimeStatusText: null,
          finalAgentMessage: finalText || prev.finalAgentMessage || null,
          error: null,
        };
      } else if (eventName === "turn:failed") {
        this.liveActivityBySessionId[sid] = {
          status: "failed",
          lastCompletedMessage,
          runtimeStatusText: null,
          finalAgentMessage: prev.finalAgentMessage ?? null,
          error: payload.error?.trim() || prev.error || null,
        };
      } else if (eventName === "turn:cancelled") {
        this.liveActivityBySessionId[sid] = {
          status: "interrupted",
          lastCompletedMessage,
          runtimeStatusText: null,
          finalAgentMessage: prev.finalAgentMessage ?? null,
          error: prev.error ?? null,
        };
      } else {
        const nextStatus = eventName === "turn:suspended" ? "waiting_approval" : "running";
        const resolved = resolveAgentRuntimeStatus({
          isSubmitting: true,
          phase: normalizeRuntimePhase(payload.phase, eventName),
          toolActivities: payload.toolActivities ?? [],
          streamingReasoning: Boolean(payload.reasoningContent),
          hasStreamingContent: Boolean(payload.text),
        });
        const runtimeStatusText = resolved
          ? formatRuntimeToolDetail(resolved)
          : eventName === "turn:suspended"
            ? "等待确认授权..."
            : prev.runtimeStatusText ?? null;
        this.liveActivityBySessionId[sid] = {
          status: nextStatus,
          lastCompletedMessage,
          runtimeStatusText,
          finalAgentMessage: prev.finalAgentMessage ?? null,
          error: null,
        };
      }

      if (this.activeSubSession && this.activeSubSession.sessionId === sid) {
        const updatedStatus = this.liveActivityBySessionId[sid]?.status;
        if (updatedStatus) {
          this.activeSubSession = { ...this.activeSubSession, status: updatedStatus };
        }
      }
    },

    /// 启动子会话实时事件追踪（引用计数，多面板共用同一组 safeListen 监听器）。
    startEventTracking(): void {
      teamEventRefCount += 1;
      if (!isTauriAvailable()) return;
      if (teamEventUnlisteners.length > 0 || teamEventInitPromise !== null) return;
      const myEpoch = ++teamEventEpoch;
      const initTask = (async () => {
        for (const eventName of TEAM_TURN_EVENTS) {
          try {
            const unlisten = await safeListen<TurnStreamEvent>(eventName, ({ payload }) => {
              if (payload) {
                this.applyTurnStreamEvent(eventName, payload);
              }
            });
            if (teamEventRefCount === 0 || teamEventEpoch !== myEpoch) {
              unlisten();
              return;
            }
            teamEventUnlisteners.push(unlisten);
          } catch {
            // 单条监听注册失败不影响其余事件与轮询兜底
          }
        }
      })();
      teamEventInitPromise = initTask;
      void initTask.finally(() => {
        if (teamEventInitPromise === initTask) {
          teamEventInitPromise = null;
        }
        if (teamEventRefCount === 0 && teamEventEpoch === myEpoch) {
          cleanupTeamEventListeners();
        }
      });
    },

    /// 释放一次事件追踪引用；归零后清理全部监听器。
    stopEventTracking(): void {
      teamEventRefCount = Math.max(0, teamEventRefCount - 1);
      if (teamEventRefCount > 0) return;
      teamEventEpoch += 1;
      cleanupTeamEventListeners();
    },

    /// 面板挂载期间启动轮询与实时事件追踪（引用计数，多面板共用同一 timer）。
    startPolling(): void {
      teamPollRefCount += 1;
      this.startEventTracking();
      if (teamPollTimer !== null) return;
      teamPollTimer = setInterval(() => {
        void this.fetchTeamOverview(this.currentSessionId);
      }, TEAM_POLL_INTERVAL_MS);
    },

    /// 面板卸载时释放一次引用；归零后停止轮询与实时事件追踪。
    stopPolling(): void {
      this.stopEventTracking();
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
          this.liveActivityBySessionId = {};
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
        this.liveActivityBySessionId = {};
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
        // 后端若已返回新一轮运行态，清除此前残留的旧终态实时快照，避免状态卡死或回退。
        for (const member of this.members) {
          const msid = member.session_id?.trim();
          if (!msid) continue;
          const live = this.liveActivityBySessionId[msid];
          if (
            live &&
            (live.status === "completed" || live.status === "failed" || live.status === "interrupted") &&
            member.status === "running" &&
            member.is_driving !== false
          ) {
            delete this.liveActivityBySessionId[msid];
          }
        }
        for (const run of this.subagentRuns) {
          const rsid = run.session_id?.trim();
          if (!rsid) continue;
          const live = this.liveActivityBySessionId[rsid];
          if (
            live &&
            (live.status === "completed" || live.status === "failed" || live.status === "interrupted") &&
            run.status === "running"
          ) {
            delete this.liveActivityBySessionId[rsid];
          }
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

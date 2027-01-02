// Ask (Interaction control request) and Plan projections for the PA-076 host
// control surface (task 4.4 frontend). Field names mirror the backend's camelCase
// serde projections (crates/pony-agent-core/src/agent/tool_runtime.rs and
// plan_state.rs) so `safeInvoke` payloads can be typed directly.

export type PendingAskState = "pending" | "consumed" | "cancelled" | "expired" | string;

/** Ask 呈现意图：方案审阅（对齐 DSH `intent: { kind: 'plan-review' }`）。 */
export type PlanReviewIntent = {
  kind: "plan_review";
  approveLabel: string;
  keepPlanningLabel?: string;
  plan: string;
  callId?: string | null;
  planRevision?: number;
};

export type PendingAsk = {
  requestId: string;
  requestKind: "interaction" | "approval" | string;
  sessionId?: string | null;
  runId?: string | null;
  turnId: string;
  callId: string;
  descriptorSnapshotId?: string | null;
  descriptorId?: string | null;
  finalArgsDigest?: string | null;
  policyDigest?: string | null;
  nonce?: string | null;
  version: number;
  expiresAtMs: number;
  state: PendingAskState;
  prompt?: string | null;
  options?: unknown[] | null;
  /** ADR 0117：模型在 `ask_user` 里声明的多选意图（缺失 / `false` ⇒ 单选）。 */
  multiSelect?: boolean | null;
  /** 可选呈现意图（如 `plan_review`），不认识的客户端自动回退通用 Ask 流程。 */
  intent?: PlanReviewIntent | Record<string, unknown> | null;
};

/**
 * Ask lifecycle disposition (ADR 0074). Mirrors the backend `AskLifecycleState` snake_case
 * serde projection (crates/pony-agent-core/src/agent/ask_persistence.rs): only `pending`
 * requests may be surfaced to the user, and the four terminal states are not interchangeable
 * (`cancelled` = explicit ignore, `superseded` = a newer user message made it moot,
 * `orphaned` = owning session was archived and GC reclaimed the record).
 */
export type AskLifecycleState =
  | "pending"
  | "answered"
  | "cancelled"
  | "superseded"
  | "orphaned";

/** Control-request kind: an Ask (`interaction`) or an Approval request. */
export type AskKind = "interaction" | "approval";

/**
 * Durable Ask record (ADR 0074). Mirrors the backend `PersistedAsk` camelCase serde projection
 * (crates/pony-agent-core/src/agent/ask_persistence.rs). Unlike `PendingAsk` this record carries
 * no `expiresAtMs`: wall-clock TTL is no longer product semantics. `version` + `nonce` are
 * persisted so an answer is a cross-process compare-and-swap, and `sessionId` is mandatory
 * because it is the recovery key used to rebuild the Ask panel after a restart.
 */
export type PersistedAsk = {
  requestId: string;
  version: number;
  nonce: string;
  sessionId: string;
  runId?: string | null;
  turnId: string;
  callId: string;
  kind: AskKind;
  prompt: string;
  options: string[];
  state: AskLifecycleState;
  createdAtMs: number;
  answeredAtMs?: number | null;
};

/**
 * Stable Ask rejection codes (contract §4). The host must map these to the Chinese user-facing
 * copy and keep the raw code in runtime logs only — never render it in a panel.
 */
export type AskPersistenceErrorCode =
  | "ask_state_conflict"
  | "ask_version_mismatch"
  | "ask_nonce_mismatch"
  | "ask_not_found";

export type TodoItemStatus = "pending" | "in_progress" | "completed";

export type TodoItem = {
  content: string;
  status: TodoItemStatus;
};

/**
 * 会话级 **Plan 模式**投影（ADR 2026-11-27-plan-mode-dsh-alignment-and-task-count）。
 *
 * Plan 不是任务清单：这里只有模式开关与一份 Markdown 方案正文。步骤进度归 Todo
 * （`todoProgress`），团队分工归 team_task_*，长程目标归 goal store。
 */
export type PlanModeState = {
  sessionId: string;
  /** 生效值（含未 commit 的 pending 意图）。 */
  active: boolean;
  /** 最近一次提交审核的方案正文（Markdown）；未提交时为 null。 */
  plan?: string | null;
  /** 该方案是否已获用户批准。 */
  planApproved: boolean;
  /** 状态迁移版本号。 */
  revision: number;
  /** 未落地的切换意图（宿主 pre-step 时 commit）。 */
  pending?: boolean | null;
  /** 已落地的开关值（与 `active` 的区别仅在 pending 存在时）。 */
  committedActive?: boolean;
  /** 激活期注入模型的策略段文案。 */
  policy?: string;
  /** 审核卡片的固定选项（批准执行 / 继续规划）。 */
  reviewOptions?: string[];
};

/**
 * Graph Ask wait binding (design.md Decision 5, PA-076 phase-4 P0). Mirrors the backend
 * `GraphAskWaitBinding` camelCase serde projection (crates/pony-agent-core/src/agent/graph.rs).
 * The host resumes the bound run with `graph_resume_ask` using `expectedVersion` — the version
 * the binding was created with, not the post-consumption request version.
 */
export type GraphAskWait = {
  requestId: string;
  expectedVersion: number;
  runId: string;
  turnId: string;
  sessionId?: string | null;
  callId: string;
  toolName: string;
  assistantTranscript?: unknown;
  createdAtMs: number;
};

/**
 * Outcome of `graph_resume_ask` — the run is back to `Ready` and the caller receives exactly one
 * terminal tool result to inject for the original `callId` before the run continues.
 */
export type GraphAskResumeOutcome = {
  requestId: string;
  runId: string;
  turnId: string;
  callId: string;
  toolName: string;
  answer: unknown;
  terminalResult: unknown;
};

export type ApprovalDecision = "allow_once" | "allow_session";

export type PendingApproval = {
  requestId: string;
  requestKind: "approval" | string;
  sessionId?: string | null;
  runId?: string | null;
  turnId: string;
  callId: string;
  descriptorId?: string | null;
  prompt?: string | null;
  options?: Record<string, unknown> | null;
  version: number;
  expiresAtMs?: number | null;
  state: PendingAskState;
};

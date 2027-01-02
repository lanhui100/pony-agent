export type TeammateStatus =
  | "provisioning"
  | "active"
  | "running"
  | "inactive"
  | "failed"
  | "interrupted";

export interface TeammateMember {
  target: string;
  name: string;
  role: string;
  status: TeammateStatus;
  description: string;
  /** 队友独立会话 id（用于点击查看子会话；尚未产生会话时为 null）。 */
  session_id?: string | null;
  /** 读时快照：是否有后台驱动线程正在跑该 target。 */
  is_driving?: boolean;
  /** 上一轮驱动失败的错误文本；成功收口后缺席。 */
  last_error?: string | null;
  /** 读时快照：队友当前生效的工作区写域白名单；`[]` 为严格只读，缺席表示未限定写域。 */
  write_scopes?: string[] | null;
  last_completed_message?: string | null;
  runtime_status_text?: string | null;
  output_preview?: string | null;
  model?: string | null;
  started_at_ms?: number | null;
  finished_at_ms?: number | null;
  preset_id?: string | null;
}

export type SubagentRunStatus =
  | "running"
  | "waiting_approval"
  | "completed"
  | "failed"
  | "interrupted";

export interface SubagentRunItem {
  session_id: string;
  description: string;
  status: SubagentRunStatus;
  parent_session_id?: string | null;
  started_at_ms: number;
  error?: string | null;
  name?: string | null;
  role?: string | null;
  last_completed_message?: string | null;
  runtime_status_text?: string | null;
  output_preview?: string | null;
  finished_at_ms?: number | null;
  model?: string | null;
  preset_id?: string | null;
}

export interface TeamTaskItem {
  task_id: string;
  subject: string;
  description: string;
  status: "pending" | "in_progress" | "completed" | "deleted";
  owner?: string | null;
  revision: number;
  created_at_ms: number;
  write_scopes: string[];
  blocked_by: string[];
}

/** 历史会话里的只读智能体行类型（只读历史行：不可进入、不可发送）。 */
export type HistoryAgentKind = "teammate" | "subagent" | "acpDelegate";

/** 历史会话里的只读智能体行（只读历史行：不可进入、不可发送）。 */
export interface HistoryAgentRow {
  kind: HistoryAgentKind;
  name: string;
  role?: string | null;
  description: string;
  status: string;
  model?: string | null;
  error?: string | null;
  sessionId?: string | null;
  displayName?: string | null;
  lastCompletedMessage?: string | null;
  outputPreview?: string | null;
}

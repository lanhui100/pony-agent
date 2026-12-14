/**
 * 桌面端后台子任务/队友结算时间线与空闲自动唤醒 helper。
 *
 * 作为独立模块导出而非挂进 Pinia actions，保持 runtime store 冻结表面（83/18/97）不变。
 * 核心语义与 TUI 完全对齐：
 * - 运行中软注入事件 `turn:subagent_settled` 直接落成 `role: "system"` 时间线条目，绝不进 `pendingQueuedMessages`；
 * - 空闲态仅在无活跃轮、非历史视图、未打开子会话抽屉且 `pendingQueuedMessages` 为空时拉取结算；
 * - 若在 `team_drain_settlements` 在飞期间发生会话切换、用户抢先发送/排队、打开子会话或切历史视图，
 *   通过 `team_requeue_settlements` 安全回放，绝不静默丢失结算摘要或污染历史视图；
 * - 空闲唤醒绝不伪造用户气泡，绝不覆盖草稿框 `draftMessage`，先校验 Provider + API Key + Model 就绪，
 *   且遵循用户主动停止后的抑制策略。
 */

import { isHistoricalMode } from "@/lib/runtime/history";
import { isTauriAvailable, safeInvoke } from "@/lib/tauri";
import { useProviderStore } from "@/stores/providers";
import { startGoalRound } from "./orchestration";
import {
  isSubagentSettlementAutoWakeSuppressed,
  isTeamSubSessionOpen,
} from "./subagent-settlement-policy";
import type { RuntimeStoreThis } from "./types";

export interface TeamDrainSettlementsResponse {
  notices: Array<{
    parent_session_id: string;
    subagent_id: string;
    description: string;
    stop_reason: string;
    output_preview?: string | null;
    error?: string | null;
    settled_at_ms: number;
    actor_kind?: "subagent" | "teammate" | "job" | null;
  }>;
  message: string;
  displayText?: string;
  needsWakeup?: boolean;
}

const drainingSessionIds = new Set<string>();
let systemNoticeSeq = 0;

function isProviderReadyForAutoWake(): boolean {
  const providerStore = useProviderStore();
  const provider = providerStore.currentProvider;
  const model = providerStore.currentModel;
  if (!provider || !model) {
    return false;
  }
  const hasApiKey = Boolean(provider.apiKeyPresent || provider.apiKeyValue?.trim());
  return hasApiKey;
}

function requeueDrainedSettlements(
  sessionId: string,
  notices: TeamDrainSettlementsResponse["notices"]
): void {
  if (!sessionId || notices.length === 0 || !isTauriAvailable()) {
    return;
  }
  void safeInvoke("team_requeue_settlements", {
    sessionId,
    notices,
  }).catch(() => {});
}

/**
 * 向时间线写入面向用户的系统通知条目（不伪造用户气泡，不触碰排队队列与草稿框）。
 */
export function pushSubagentSettledSystemNotice(
  store: RuntimeStoreThis,
  turnId: string,
  text: string
): boolean {
  const normalized = text.trim();
  const normalizedTurnId = turnId.trim();
  if (!normalized || !normalizedTurnId) {
    return false;
  }

  // 防同轮紧邻重复（例如重连或重复分发同一条提示）
  const lastInTurn = [...store.messages]
    .reverse()
    .find((msg) => msg.turnId === normalizedTurnId && msg.role === "system");
  if (lastInTurn && lastInTurn.content === normalized) {
    return false;
  }

  systemNoticeSeq += 1;
  store.messages.push({
    id: `system-subagent-${Date.now()}-${systemNoticeSeq}`,
    turnId: normalizedTurnId,
    role: "system",
    content: normalized,
    status: "done",
  });
  return true;
}

/**
 * 判断当前是否满足空闲消费后台子任务结算的全部门禁条件。
 */
export function canDrainIdleSubagentSettlements(
  store: RuntimeStoreThis,
  hasActiveSubSession?: boolean
): boolean {
  if (!isTauriAvailable()) {
    return false;
  }
  const sid = store.sessionId?.trim();
  if (!sid) {
    return false;
  }
  const subSessionOpen = hasActiveSubSession ?? isTeamSubSessionOpen();
  if (subSessionOpen) {
    return false;
  }
  if (store.isSubmitting || store.activeTurnId) {
    return false;
  }
  if (isHistoricalMode(store.historyCursorMode)) {
    return false;
  }
  // 用户主动排队消息优先（FIFO），避免后台结算插队覆盖用户意图。
  if (store.pendingQueuedMessages.length > 0) {
    return false;
  }
  return true;
}

/**
 * 落盘一条用户可读的系统时间线条目，并在满足唤醒条件时由 Lead 自动汇总结果。
 * 返回值表示是否实际发起了 Lead 自动唤醒轮。
 */
export async function startSubagentSettlementWakeup(
  store: RuntimeStoreThis,
  prompt: string,
  displayText: string,
  needsWakeup: boolean
): Promise<boolean> {
  // 历史只读视图不得写入消息或触发落盘
  if (isHistoricalMode(store.historyCursorMode)) {
    return false;
  }

  const displayLabel = displayText.trim() || "后台子任务已完成";
  const normalizedPrompt = prompt.trim();
  const requestId = `turn-settle-${Date.now()}-${++systemNoticeSeq}`;

  const canWake =
    needsWakeup &&
    Boolean(normalizedPrompt) &&
    isTauriAvailable() &&
    !isTeamSubSessionOpen() &&
    !store.isSubmitting &&
    !store.activeTurnId &&
    store.pendingQueuedMessages.length === 0 &&
    !isSubagentSettlementAutoWakeSuppressed(store.sessionId);

  if (!canWake) {
    const fallbackTurnId =
      store.activeTurnId ||
      store.messages[store.messages.length - 1]?.turnId ||
      requestId;
    pushSubagentSettledSystemNotice(store, fallbackTurnId, displayLabel);
    store.scheduleDeferredPersist();
    return false;
  }

  // 与 TUI 一致：在进入 isSubmitting 前先检查当前 Provider + API Key + Model 是否就绪，避免空跑报错。
  if (!isProviderReadyForAutoWake()) {
    pushSubagentSettledSystemNotice(store, requestId, displayLabel);
    store.scheduleDeferredPersist();
    return false;
  }

  // 先落系统时间线条目（与唤醒轮共用 requestId，渲染在 Lead 汇总正文上方；不伪造用户气泡）
  pushSubagentSettledSystemNotice(store, requestId, displayLabel);
  store.scheduleDeferredPersist();

  return startGoalRound(store, normalizedPrompt, displayLabel, {
    requestId,
    failurePrefix: "后台子任务自动汇总失败",
  });
}

/**
 * 空闲态拉取并消费当前宿主会话的后台子任务结算队列。
 * 并发调用通过 `drainingSessionIds` 按会话串行互斥；
 * 若在 IPC 在飞期间发生会话切换、用户发送/排队、打开子会话或进入历史视图，
 * 立即将通知回放给原宿主会话，避免丢失结果摘要。
 */
export async function drainIdleSubagentSettlements(
  store: RuntimeStoreThis,
  options?: { hasActiveSubSession?: boolean }
): Promise<boolean> {
  if (!canDrainIdleSubagentSettlements(store, options?.hasActiveSubSession)) {
    return false;
  }
  const sid = store.sessionId.trim();
  if (drainingSessionIds.has(sid)) {
    return false;
  }

  drainingSessionIds.add(sid);
  try {
    const res = await safeInvoke<TeamDrainSettlementsResponse>("team_drain_settlements", {
      sessionId: sid,
    });
    if (!res || !Array.isArray(res.notices) || res.notices.length === 0) {
      return false;
    }
    // 防竞态：await 期间会话切换，或不再满足空闲消费条件（用户抢先发送/排队、打开子会话、切历史视图）
    // 均回放原宿主队列，避免通知与结果摘要被永久吞掉。
    if (
      store.sessionId?.trim() !== sid ||
      !canDrainIdleSubagentSettlements(store)
    ) {
      requeueDrainedSettlements(sid, res.notices);
      return false;
    }
    const displayText = res.displayText?.trim() || "后台子任务已完成";
    const prompt = res.message?.trim() || "";
    const needsWakeup = Boolean(res.needsWakeup) && Boolean(prompt);
    return await startSubagentSettlementWakeup(store, prompt, displayText, needsWakeup);
  } catch {
    return false;
  } finally {
    drainingSessionIds.delete(sid);
  }
}

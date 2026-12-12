/**
 * 后台子任务结算自动唤醒策略与子会话打开态跟踪（模块级轻量状态，不改动冻结的 Pinia store 表面）。
 *
 * 规则与 TUI `SettlementAutoWakePolicy` 对齐：
 * - 用户主动停止（`stopReason === "user"`）后，抑制当前会话的后台子任务空闲自动唤醒，
 *   但仍保留时间线系统提示；
 * - 用户发起新一轮提交或重置会话运行态时解除抑制；
 * - 当 Team 子会话抽屉打开时，暂缓消费主会话的空闲结算队列，避免打断用户查看子会话。
 */

const suppressedAutoWakeSessions = new Set<string>();
let teamSubSessionOpen = false;

function normalizeSessionKey(sessionId?: string | null): string | null {
  const trimmed = sessionId?.trim();
  return trimmed ? trimmed : null;
}

export function markSubagentSettlementAutoWakeSuppressed(sessionId?: string | null): void {
  const key = normalizeSessionKey(sessionId);
  if (key) {
    suppressedAutoWakeSessions.add(key);
  }
}

export function clearSubagentSettlementAutoWakeSuppression(sessionId?: string | null): void {
  const key = normalizeSessionKey(sessionId);
  if (key) {
    suppressedAutoWakeSessions.delete(key);
  }
}

export function isSubagentSettlementAutoWakeSuppressed(sessionId?: string | null): boolean {
  const key = normalizeSessionKey(sessionId);
  return key ? suppressedAutoWakeSessions.has(key) : false;
}

export function setTeamSubSessionOpen(open: boolean): void {
  teamSubSessionOpen = open;
}

export function isTeamSubSessionOpen(): boolean {
  return teamSubSessionOpen;
}

/** 仅用于单测重置模块级状态，避免跨用例串扰。 */
export function resetSubagentSettlementPolicyForTest(): void {
  suppressedAutoWakeSessions.clear();
  teamSubSessionOpen = false;
}

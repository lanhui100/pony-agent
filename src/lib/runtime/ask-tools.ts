/**
 * PA-114: recognize every spelling of the builtin Ask tool across the frontend surface.
 *
 * The backend registers the first-class primitive `ask_user` (product name `Ask`) and keeps the
 * legacy spellings (`ask`, `builtin:ask`, `builtin:ask_user`) resolvable. Matching is
 * case-insensitive for the `Ask`/`ask` spellings so trace projections and merged tool calls never
 * fall back to the generic row for this tool.
 */
const ASK_TOOL_NAMES = new Set([
  "ask_user",
  "ask",
  "builtin:ask",
  "builtin:ask_user"
]);

export function isAskToolName(name: string): boolean {
  const trimmed = String(name ?? "").trim().toLowerCase();
  if (!trimmed) {
    return false;
  }
  return ASK_TOOL_NAMES.has(trimmed);
}

/**
 * 识别 `control_outcome_pending` 挂起控制哨兵载荷（支持对象或 JSON 字符串，
 * 并在极端截断场景下做安全字符串兜底）。
 */
function isControlOutcomePendingError(err: unknown): boolean {
  if (!err || typeof err !== "object") {
    return false;
  }
  const rec = err as Record<string, unknown>;
  return rec.code === "control_outcome_pending" || rec.kind === "control_outcome_pending";
}

export function isControlOutcomePendingPayload(value: unknown): boolean {
  if (!value) {
    return false;
  }
  if (typeof value === "string") {
    try {
      const parsed: unknown = JSON.parse(value);
      return isControlOutcomePendingPayload(parsed);
    } catch {
      return value.includes('"control_outcome_pending"');
    }
  }
  if (typeof value === "object") {
    const rec = value as Record<string, unknown>;
    if (isControlOutcomePendingError(rec.error)) {
      return true;
    }
    if (Array.isArray(rec.results)) {
      return rec.results.some((entry) => {
        if (!entry || typeof entry !== "object") {
          return false;
        }
        const item = entry as Record<string, unknown>;
        if (isControlOutcomePendingError(item.error)) {
          return true;
        }
        if (item.output && typeof item.output === "object") {
          return isControlOutcomePendingError((item.output as Record<string, unknown>).error);
        }
        return false;
      });
    }
    return false;
  }
  return false;
}

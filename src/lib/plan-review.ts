import type { PendingAsk, PlanReviewIntent } from "@/types/ask-plan";

/**
 * 严格收窄 `intent: plan_review`（对齐 DSH `planReviewOf` 与后端/TUI 唯一口径）：
 * 仅当 `requestKind === "interaction"`、非多选、二元选项（`options.length === 2`）、
 * 非空 `plan`、`approveLabel` 与 `keepPlanningLabel` 均命中不同选项且不冲突时才接管，
 * 否则返回 `null` 回退通用 Ask 流程。
 */
export function planReviewOf(ask: PendingAsk | null | undefined): PlanReviewIntent | null {
  if (!ask || ask.multiSelect) return null;
  if (ask.requestKind !== "interaction") return null;
  const intent = ask.intent;
  if (!intent || typeof intent !== "object") return null;
  const record = intent as Record<string, unknown>;
  if (record.kind !== "plan_review") return null;
  const plan = typeof record.plan === "string" ? record.plan.trim() : "";
  const approveLabel = typeof record.approveLabel === "string" ? record.approveLabel.trim() : "";
  if (!plan || !approveLabel) return null;
  const options = Array.isArray(ask.options) ? ask.options : [];
  if (options.length !== 2) return null;
  const optionLabel = (opt: unknown): string => {
    if (typeof opt === "string") return opt.trim();
    if (opt && typeof opt === "object") {
      const label = (opt as Record<string, unknown>).label;
      return typeof label === "string" ? label.trim() : "";
    }
    return "";
  };
  const labels = options.map(optionLabel);
  if (!labels.includes(approveLabel)) return null;
  const keepPlanningLabel =
    typeof record.keepPlanningLabel === "string" && record.keepPlanningLabel.trim()
      ? record.keepPlanningLabel.trim()
      : "继续规划";
  if (
    keepPlanningLabel === approveLabel ||
    keepPlanningLabel === "批准执行" ||
    keepPlanningLabel.toLowerCase() === "approve" ||
    !labels.includes(keepPlanningLabel)
  ) {
    return null;
  }
  return {
    kind: "plan_review",
    approveLabel,
    keepPlanningLabel,
    plan,
    callId: typeof record.callId === "string" ? record.callId : null,
    planRevision: typeof record.planRevision === "number" ? record.planRevision : undefined
  };
}

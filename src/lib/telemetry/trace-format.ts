import type { ToolActivity } from "@/types/runtime";

/**
 * 共享 Trace / 监控格式化与权限标签工具（B1795831359003 收口：消除
 * HomeTracePanel.vue 与 ModelMonitorPage.vue 之间的 7 处重复实现）。
 */

export function formatInteger(value?: number | null, emptyFallback = ""): string {
  if (value == null) {
    return emptyFallback;
  }
  return value.toLocaleString("zh-CN");
}

export function formatDurationMs(durationMs?: number | null, emptyFallback = ""): string {
  if (durationMs == null) {
    return emptyFallback;
  }
  return durationMs < 1000 ? `${Math.round(durationMs)} ms` : `${(durationMs / 1000).toFixed(2)} s`;
}

export function permissionScopeLabel(activity: ToolActivity, emptyFallback = ""): string {
  const scope = (
    activity.capabilityInvocation?.permissionFacts?.permissionScope
    || activity.capabilityInvocation?.permissionScope
    || ""
  ).trim();
  return scope || emptyFallback;
}

export function approvalLabel(activity: ToolActivity): string {
  const facts = activity.capabilityInvocation?.permissionFacts;
  const mode = facts?.approvalMode?.trim();
  if (mode) {
    return mode;
  }
  const requiresApproval = facts?.requiresApproval ?? activity.capabilityInvocation?.requiresApproval;
  return requiresApproval ? "required" : "none";
}

export function permissionSourceLabel(activity: ToolActivity, emptyFallback = ""): string {
  return (
    activity.capabilityInvocation?.permissionFacts?.decisionSource
    || activity.capabilityInvocation?.sourceKind
    || emptyFallback
  );
}

export function capabilityFailureLabel(failureKind?: string | null, emptyFallback = ""): string {
  switch (failureKind) {
    case "permission_denied":
      return "权限拒绝 (permission_denied)";
    case "source_unavailable":
      return "来源不可用 (source_unavailable)";
    case "out_of_scope":
      return "超出作用域 (out_of_scope)";
    case "invocation_failed":
      return "调用失败 (invocation_failed)";
    case "malformed_response":
      return "响应异常 (malformed_response)";
    case "capability_not_found":
      return "能力不存在 (capability_not_found)";
    default:
      return failureKind || emptyFallback;
  }
}

export function toolDisplayLabel(activity: {
  displayNameZh?: string | null;
  canonicalToolName?: string | null;
  capabilityInvocation?: { capabilityId?: string | null } | null;
  name: string;
}): string {
  return (
    activity.displayNameZh?.trim()
    || activity.canonicalToolName?.trim()
    || activity.capabilityInvocation?.capabilityId?.trim()
    || activity.name
  );
}

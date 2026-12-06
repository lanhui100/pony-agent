import { describe, expect, it } from "vitest";
import {
  approvalLabel,
  capabilityFailureLabel,
  formatDurationMs,
  formatInteger,
  permissionScopeLabel,
  permissionSourceLabel,
  toolDisplayLabel,
} from "@/lib/telemetry/trace-format";
import type { ToolActivity } from "@/types/runtime";

function baseActivity(overrides: Partial<ToolActivity> = {}): ToolActivity {
  return {
    id: "act-1",
    name: "workspace_read_file",
    status: "done",
    ...overrides,
  } as ToolActivity;
}

describe("trace-format shared helpers", () => {
  it("formats integers and durations with configurable empty fallback", () => {
    expect(formatInteger(12345)).toBe("12,345");
    expect(formatInteger(null)).toBe("");
    expect(formatInteger(null, "0")).toBe("0");

    expect(formatDurationMs(420)).toBe("420 ms");
    expect(formatDurationMs(1250)).toBe("1.25 s");
    expect(formatDurationMs(undefined)).toBe("");
    expect(formatDurationMs(undefined, "--")).toBe("--");
  });

  it("resolves permission scope, approval, source, failure, and display labels", () => {
    const act = baseActivity({
      displayNameZh: "读文件",
      canonicalToolName: "Read",
      capabilityInvocation: {
        capabilityId: "builtin:workspace_read_file",
        sourceKind: "builtin",
        permissionScope: "workspace_read",
        requiresApproval: true,
        permissionFacts: {
          permissionScope: "workspace_write",
          approvalMode: "prompt",
          decisionSource: "policy_rule",
        },
      } as ToolActivity["capabilityInvocation"],
    });

    expect(permissionScopeLabel(act)).toBe("workspace_write");
    expect(permissionScopeLabel(baseActivity(), "--")).toBe("--");
    expect(approvalLabel(act)).toBe("prompt");
    expect(approvalLabel(baseActivity())).toBe("none");
    expect(permissionSourceLabel(act)).toBe("policy_rule");
    expect(permissionSourceLabel(baseActivity(), "unknown")).toBe("unknown");
    expect(capabilityFailureLabel("permission_denied")).toBe("权限拒绝 (permission_denied)");
    expect(capabilityFailureLabel(null, "ok")).toBe("ok");
    expect(toolDisplayLabel(act)).toBe("读文件");
    expect(toolDisplayLabel(baseActivity())).toBe("workspace_read_file");
  });
});

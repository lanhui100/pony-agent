import { describe, expect, it } from "vitest";
import { resolveAgentRuntimeStatus } from "@/lib/runtime/status";
import type { ToolActivity } from "@/types/runtime";

describe("resolveAgentRuntimeStatus", () => {
  it("returns null when session is idle and not submitting", () => {
    const status = resolveAgentRuntimeStatus({
      isSubmitting: false,
      phase: "idle",
      toolActivities: [],
      turnStartedAt: null,
      streamingReasoning: false,
    });
    expect(status).toBeNull();
  });

  it("identifies connecting phase", () => {
    const status = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "connecting",
      toolActivities: [],
      turnStartedAt: Date.now() - 1000,
      streamingReasoning: false,
    });
    expect(status).not.toBeNull();
    expect(status?.mode).toBe("connecting");
    expect(status?.label).toBe("准备就绪中...");
  });

  it("identifies thinking phase when reasoning stream is active", () => {
    const status = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_model",
      toolActivities: [],
      turnStartedAt: Date.now() - 3000,
      streamingReasoning: true,
    });
    expect(status).not.toBeNull();
    expect(status?.mode).toBe("thinking");
    expect(status?.label).toBe("思考中...");
  });

  it("shows waiting copy when calling model before first content token arrives", () => {
    const status = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_model",
      toolActivities: [],
      turnStartedAt: Date.now() - 2000,
      streamingReasoning: false,
      hasStreamingContent: false,
    });
    expect(status).not.toBeNull();
    expect(status?.mode).toBe("thinking");
    // 等待首字节只呈现「在等」这一事实，不出现工程细节。
    expect(status?.label).toBe("等待响应中…");
  });

  it("identifies executing tool phase with fallback label when tool name is missing", () => {
    const status = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_tool",
      toolActivities: [],
      turnStartedAt: Date.now() - 5000,
      streamingReasoning: false,
    });
    expect(status).not.toBeNull();
    expect(status?.mode).toBe("executing_tool");
    expect(status?.label).toBe("正在执行工具...");
  });

  it("identifies responding / generating phase when calling model without reasoning", () => {
    const status = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_model",
      toolActivities: [],
      turnStartedAt: Date.now() - 2000,
      streamingReasoning: false,
    });
    expect(status).not.toBeNull();
    expect(status?.mode).toBe("responding");
    expect(status?.label).toBe("正在回复...");
  });

  it("identifies executing tool phase with tool name and description", () => {
    const runningTool: ToolActivity = {
      id: "tool-1",
      name: "bash",
      status: "running",
      description: "执行命令: cargo test",
    };
    const status = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_tool",
      toolActivities: [runningTool],
      turnStartedAt: Date.now() - 5000,
      streamingReasoning: false,
    });
    expect(status).not.toBeNull();
    expect(status?.mode).toBe("executing_tool");
    expect(status?.toolName).toBe("bash");
    expect(status?.label).toBe("执行命令: cargo test");
    expect(status?.label).not.toContain("执行工具:");
  });

  it("identifies waiting user approval phase", () => {
    const status = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "waiting_user",
      toolActivities: [],
      turnStartedAt: Date.now() - 8000,
      streamingReasoning: false,
    });
    expect(status).not.toBeNull();
    expect(status?.mode).toBe("waiting_approval");
    expect(status?.label).toBe("等待确认授权...");
  });

  it("preserves fixed startTime instead of drifting across evaluations", () => {
    const fixedStartTime = 1700000000000;
    const status1 = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_model",
      turnStartedAt: fixedStartTime,
      hasStreamingContent: true,
    });
    const status2 = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_model",
      turnStartedAt: fixedStartTime,
      hasStreamingContent: true,
    });
    expect(status1?.startTime).toBe(fixedStartTime);
    expect(status2?.startTime).toBe(fixedStartTime);
  });

  it("identifies tool drafting phase when tool is planned or drafting", () => {
    const plannedTool: ToolActivity = {
      id: "tool-plan-1",
      name: "read_file",
      canonicalToolName: "Read",
      displayNameZh: "读取文件",
      status: "planned",
      description: "读取 Cargo.toml",
    };
    const status = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_model",
      toolActivities: [plannedTool],
      turnStartedAt: Date.now() - 1500,
      streamingReasoning: false,
      hasStreamingContent: false,
    });
    expect(status).not.toBeNull();
    expect(status?.mode).toBe("tool_drafting");
    expect(status?.label).toBe("读取 Cargo.toml");
    expect(status?.canonicalToolName).toBe("Read");
  });

  it("identifies retrying phase when retryAttempt is greater than 0", () => {
    const status = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_model",
      toolActivities: [],
      turnStartedAt: Date.now() - 3000,
      streamingReasoning: false,
      retryAttempt: 2,
      retryMax: 3,
    });
    expect(status).not.toBeNull();
    expect(status?.mode).toBe("retrying");
    expect(status?.label).toBe("正在重试（2/3）...");
    expect(status?.retryAttempt).toBe(2);
    expect(status?.retryMax).toBe(3);
  });

  it("picks the latest running tool activity when multiple tools run concurrently", () => {
    const status = resolveAgentRuntimeStatus({
      isSubmitting: true,
      phase: "calling_tool",
      toolActivities: [
        {
          id: "tool-1",
          name: "read_file",
          canonicalToolName: "Read",
          displayNameZh: "读取",
          status: "running",
          description: "读取 README.md",
        },
        {
          id: "tool-2",
          name: "exec",
          canonicalToolName: "Run",
          displayNameZh: "运行",
          status: "running",
          description: "执行全量测试",
        },
      ],
      turnStartedAt: Date.now() - 2000,
    });
    expect(status?.mode).toBe("executing_tool");
    expect(status?.label).toBe("执行全量测试");
    expect(status?.detail).toBe("执行全量测试");
  });
});

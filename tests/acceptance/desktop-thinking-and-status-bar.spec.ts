import { mount } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import AgentRuntimeStatusBar from "@/components/chat/AgentRuntimeStatusBar.vue";
import { STREAM_FLUSH_EAGER_CHARS } from "@/lib/runtime/constants";
import { resolveAgentRuntimeStatus, type AgentRuntimeStatus } from "@/lib/runtime/status";
import { useRuntimeStore } from "@/stores/runtime";
import type { ToolActivity } from "@/types/runtime";

describe("desktop-thinking-and-status-bar acceptance contract", () => {
  describe("Contract 1: 工具状态直接显示 description，去除工具中文映射名与前缀", () => {
    it("resolves executing_tool label directly from normalized description without prefix or mapped name", () => {
      const runningTool: ToolActivity = {
        id: "tool-exec-1",
        name: "bash",
        canonicalToolName: "Run",
        displayNameZh: "执行终端",
        status: "running",
        description: "  执行命令:   cargo test  ",
      };

      const status = resolveAgentRuntimeStatus({
        isSubmitting: true,
        phase: "calling_tool",
        toolActivities: [runningTool],
        turnStartedAt: 1700000000000,
        streamingReasoning: false,
      });

      expect(status?.mode).toBe("executing_tool");
      expect(status?.label).toBe("执行命令: cargo test");
      expect(status?.label).not.toContain("执行工具:");
      expect(status?.label).not.toContain("执行终端");
      expect(status?.label).not.toContain("bash");
      expect(status?.label).not.toContain("Run");
    });

    it("resolves tool_drafting label directly from normalized description without prefix or mapped name", () => {
      const plannedTool: ToolActivity = {
        id: "tool-plan-1",
        name: "read_file",
        canonicalToolName: "Read",
        displayNameZh: "读取文件",
        status: "planned",
        description: "  读取  Cargo.toml ",
      };

      const status = resolveAgentRuntimeStatus({
        isSubmitting: true,
        phase: "calling_model",
        toolActivities: [plannedTool],
        turnStartedAt: 1700000000000,
        streamingReasoning: false,
        hasStreamingContent: false,
      });

      expect(status?.mode).toBe("tool_drafting");
      expect(status?.label).toBe("读取 Cargo.toml");
      expect(status?.label).not.toContain("准备调用工具:");
      expect(status?.label).not.toContain("读取文件");
      expect(status?.label).not.toContain("read_file");
    });

    it.each([
      { desc: undefined, label: "empty/undefined" },
      { desc: "   ", label: "whitespace" },
      { desc: "Tool call in progress.", label: "progress placeholder" },
      { desc: "Tool call finished with status succeeded", label: "finished placeholder" },
      { desc: "当前待执行 2 个子调用", label: "subcall count placeholder" },
    ])("falls back to generic label for $label description in executing_tool and tool_drafting", ({ desc }) => {
      const execStatus = resolveAgentRuntimeStatus({
        isSubmitting: true,
        phase: "calling_tool",
        toolActivities: [
          {
            id: "tool-exec-ph",
            name: "bash",
            canonicalToolName: "Run",
            displayNameZh: "执行终端",
            status: "running",
            description: desc,
          },
        ],
        turnStartedAt: null,
      });
      expect(execStatus?.mode).toBe("executing_tool");
      expect(execStatus?.label).toBe("正在执行工具...");

      const planStatus = resolveAgentRuntimeStatus({
        isSubmitting: true,
        phase: "calling_model",
        toolActivities: [
          {
            id: "tool-plan-ph",
            name: "read_file",
            canonicalToolName: "Read",
            displayNameZh: "读取文件",
            status: "planned",
            description: desc,
          },
        ],
        turnStartedAt: null,
      });
      expect(planStatus?.mode).toBe("tool_drafting");
      expect(planStatus?.label).toBe("准备调用工具...");
    });

    it("renders normalized detail directly in AgentRuntimeStatusBar regardless of hideProcess", () => {
      const status: AgentRuntimeStatus = {
        mode: "executing_tool",
        label: "执行工具: 执行终端...",
        detail: "  运行  vitest 验收测试 ",
        toolName: "bash",
        canonicalToolName: "Run",
        startTime: null,
      };

      for (const hideProcess of [false, true]) {
        const wrapper = mount(AgentRuntimeStatusBar, {
          props: { status, hideProcess },
        });
        const label = wrapper.find('[data-testid="agent-runtime-status-label"]').text();
        expect(label).toBe("运行 vitest 验收测试");
        expect(label).not.toContain("执行工具:");
        expect(label).not.toContain("· ");
      }
    });

    it("falls back to status.label (stripping trailing ellipsis when elapsedText is shown) when detail is empty or placeholder", () => {
      const status: AgentRuntimeStatus = {
        mode: "executing_tool",
        label: "正在执行工具...",
        detail: "Tool call in progress.",
        toolName: "bash",
        startTime: Date.now() - 2500,
      };

      const wrapper = mount(AgentRuntimeStatusBar, {
        props: { status },
      });

      expect(wrapper.find('[data-testid="agent-runtime-status-label"]').text()).toBe("正在执行工具");
      expect(wrapper.find('[data-testid="agent-runtime-status-elapsed"]').exists()).toBe(true);
    });
  });

  describe("Contract 2: 底部状态栏轮换无旧消息残影重叠", () => {
    beforeEach(() => {
      vi.useFakeTimers();
    });

    afterEach(() => {
      vi.useRealTimers();
    });

    it("never renders .runtime-status-label-fall ghost nodes while keeping single-node in-place update and data-pds-status alternation", async () => {
      const wrapper = mount(AgentRuntimeStatusBar, {
        props: {
          status: {
            mode: "thinking",
            label: "思考中...",
            startTime: null,
          },
        },
      });

      const originalLabelEl = wrapper.find('[data-testid="agent-runtime-status-label"]').element;

      await wrapper.setProps({
        status: {
          mode: "executing_tool",
          label: "读取 Cargo.toml",
          detail: "读取 Cargo.toml",
          toolName: "read_file",
          startTime: null,
        },
      });

      expect(wrapper.find(".runtime-status-label-fall").exists()).toBe(false);
      expect(wrapper.find('[data-testid="agent-runtime-status-bar"]').text()).not.toContain("思考中");
      const labelAfterFirst = wrapper.find('[data-testid="agent-runtime-status-label"]');
      expect(labelAfterFirst.element).toBe(originalLabelEl);
      expect(labelAfterFirst.text()).toBe("读取 Cargo.toml");
      expect(labelAfterFirst.attributes("data-pds-status")).toBe("enter");

      await wrapper.setProps({
        status: {
          mode: "responding",
          label: "正在回复...",
          startTime: null,
        },
      });
      // executing_tool -> responding 触发 MIN_STATUS_HOLD_MS (600ms) 平滑停留，推进计时器完成切换
      vi.advanceTimersByTime(650);
      await wrapper.vm.$nextTick();

      expect(wrapper.find(".runtime-status-label-fall").exists()).toBe(false);
      expect(wrapper.find('[data-testid="agent-runtime-status-bar"]').text()).not.toContain("读取 Cargo.toml");
      const labelAfterSecond = wrapper.find('[data-testid="agent-runtime-status-label"]');
      expect(labelAfterSecond.element).toBe(originalLabelEl);
      expect(labelAfterSecond.text()).toBe("正在回复...");
      expect(labelAfterSecond.attributes("data-pds-status")).toBe("enter-b");
    });
  });

  describe("Contract 3: 前端首帧思考 scheduleStreamFlush 立即释放", () => {
    beforeEach(() => {
      vi.useFakeTimers();
      setActivePinia(createPinia());
    });

    afterEach(() => {
      vi.useRealTimers();
    });

    it("flushes first short reasoning chunk synchronously without waiting for STREAM_FLUSH_INTERVAL_MS", () => {
      const store = useRuntimeStore();
      const turnId = "turn-first-frame-reasoning";
      store.sessionId = "session-first-frame-reasoning";
      store.messages = [
        {
          id: `assistant-${turnId}`,
          turnId,
          role: "assistant",
          content: "",
          reasoningContent: null,
          status: "pending",
          tokenCount: null,
        },
      ];

      const shortReasoning = "先分析当前问题。";
      expect(shortReasoning.length).toBeLessThan(STREAM_FLUSH_EAGER_CHARS);

      store.streamBufferReasoning = shortReasoning;
      store.scheduleStreamFlush(turnId);

      // 不推进定时器，断言首帧思考已同步释放
      const assistant = store.messages.find((m) => m.turnId === turnId && m.role === "assistant");
      expect(assistant?.reasoningContent).toBe(shortReasoning);
      expect(store.streamBufferReasoning).toBe("");
    });

    it("does not eagerly flush whitespace-only leading reasoning chunks until visible text arrives", () => {
      const store = useRuntimeStore();
      const turnId = "turn-whitespace-reasoning";
      store.sessionId = "session-whitespace-reasoning";
      store.messages = [
        {
          id: `assistant-${turnId}`,
          turnId,
          role: "assistant",
          content: "",
          reasoningContent: null,
          status: "pending",
          tokenCount: null,
        },
      ];

      store.streamBufferReasoning = "\n   \t";
      store.scheduleStreamFlush(turnId);

      // 纯空白首帧不触发同步释放，保持缓冲等待定时器或首个可见字符
      const assistant = store.messages.find((m) => m.turnId === turnId && m.role === "assistant");
      expect(assistant?.reasoningContent).toBeNull();
      expect(store.streamBufferReasoning).toBe("\n   \t");

      // 首个可见字符到达后立即同步释放
      store.streamBufferReasoning += "开始分析";
      store.scheduleStreamFlush(turnId);
      expect(assistant?.reasoningContent?.trim()).toBe("开始分析");
      expect(store.streamBufferReasoning).toBe("");
    });
  });
});

import { mount } from "@vue/test-utils";
import { describe, expect, it } from "vitest";
import AgentRuntimeStatusBar from "@/components/chat/AgentRuntimeStatusBar.vue";
import type { AgentRuntimeStatus } from "@/lib/runtime/status";

describe("AgentRuntimeStatusBar", () => {
  it("renders status label and icon correctly", () => {
    const status: AgentRuntimeStatus = {
      mode: "thinking",
      label: "思考中...",
      startTime: Date.now() - 3500,
    };

    const wrapper = mount(AgentRuntimeStatusBar, {
      props: { status },
    });

    const bar = wrapper.find('[data-testid="agent-runtime-status-bar"]');
    expect(bar.exists()).toBe(true);
    expect(bar.classes()).toContain("italic");
    expect(wrapper.find('[data-testid="agent-runtime-status-label"]').text()).toBe("思考中");
    expect(wrapper.find('[data-testid="agent-runtime-status-label"]').classes()).toContain("runtime-status-shimmer");
    expect(wrapper.find('[data-testid="agent-runtime-status-elapsed"]').text()).toMatch(/\d+秒/);
    const icon = wrapper.find('[data-testid="agent-runtime-status-icon"]');
    expect(icon.exists()).toBe(true);
    // Wave-11 契约（.dev-team/contracts/wave-11-status-flow.md §1 M5 / §2.9）：
    // 状态图标采用纯 CSS 2x4 Braille 点阵 SVG（runtime-status-braille，8 个点节点）
    expect(icon.classes()).toContain("runtime-status-braille");
    expect(icon.classes()).not.toContain("snake-spinner");
    expect(icon.classes()).not.toContain("animate-spin");
    expect(icon.find('[data-testid="agent-runtime-status-braille-svg"]').exists()).toBe(true);
    const dots = icon.findAll('[data-testid="agent-runtime-status-braille-dot"]');
    expect(dots).toHaveLength(8);
    for (let i = 0; i < 8; i += 1) {
      expect(dots[i].classes()).toContain(`runtime-status-braille-dot-${i}`);
    }
  });

  it("handles executing tool mode", () => {
    const status: AgentRuntimeStatus = {
      mode: "executing_tool",
      label: "执行工具: bash...",
      toolName: "bash",
      startTime: null,
    };

    const wrapper = mount(AgentRuntimeStatusBar, {
      props: { status },
    });

    expect(wrapper.find('[data-testid="agent-runtime-status-label"]').text()).toBe("执行工具: bash...");
    expect(wrapper.find('[data-testid="agent-runtime-status-elapsed"]').exists()).toBe(false);
  });

  it("removes background, border, and animate-pulse for a gentle, unobtrusive appearance", () => {
    const status: AgentRuntimeStatus = {
      mode: "connecting",
      label: "准备就绪中...",
      startTime: null,
    };

    const wrapper = mount(AgentRuntimeStatusBar, {
      props: { status },
    });

    const bar = wrapper.find('[data-testid="agent-runtime-status-bar"]');
    const classList = bar.classes();
    // 验证去除背景与边框
    const hasBackground = classList.some((c) => c.startsWith("bg-"));
    const hasBorder = classList.some((c) => c === "border" || c.startsWith("border-"));
    expect(hasBackground).toBe(false);
    expect(hasBorder).toBe(false);
    // 验证去除 animate-pulse
    expect(classList).not.toContain("animate-pulse");
  });

  it("handles error mode with alert icon and distinct text styling", () => {
    const status: AgentRuntimeStatus = {
      mode: "error",
      label: "响应超时，已停止等待",
      startTime: null,
    };

    const wrapper = mount(AgentRuntimeStatusBar, {
      props: { status },
    });

    const label = wrapper.find('[data-testid="agent-runtime-status-label"]');
    expect(label.text()).toBe("响应超时，已停止等待");
    expect(label.classes()).toContain("text-rose-600");

    const icon = wrapper.find('[data-testid="agent-runtime-status-icon"]');
    expect(icon.exists()).toBe(true);
    // 错误态保留 AlertCircle，不带 Braille 动效类，也不残留旧 snake-spinner
    expect(icon.classes()).not.toContain("snake-spinner");
    expect(icon.classes()).not.toContain("runtime-status-braille");
  });

  it("handles stopped mode with Pause icon and no Braille animation", () => {
    const status: AgentRuntimeStatus = {
      mode: "stopped",
      label: "已停止",
      startTime: null,
    };

    const wrapper = mount(AgentRuntimeStatusBar, {
      props: { status },
    });

    const icon = wrapper.find('[data-testid="agent-runtime-status-icon"]');
    expect(icon.exists()).toBe(true);
    expect(icon.classes()).not.toContain("runtime-status-braille");
    expect(icon.find('[data-testid="agent-runtime-status-braille-svg"]').exists()).toBe(false);
    expect(icon.findAll('[data-testid="agent-runtime-status-braille-dot"]')).toHaveLength(0);
  });

  it("shows tool description in hideProcess (Ctrl+O) mode and keeps normal mode concise", () => {
    const status: AgentRuntimeStatus = {
      mode: "executing_tool",
      label: "执行工具: 运行...",
      toolName: "exec",
      canonicalToolName: "Run",
      detail: "运行全量单元测试\n  cargo test",
      startTime: Date.now() - 5000,
    };

    const normalWrapper = mount(AgentRuntimeStatusBar, {
      props: { status, hideProcess: false },
    });
    expect(normalWrapper.find('[data-testid="agent-runtime-status-label"]').text()).toBe("执行工具: 运行");

    const minimalWrapper = mount(AgentRuntimeStatusBar, {
      props: { status, hideProcess: true },
    });
    const minimalLabel = minimalWrapper.find('[data-testid="agent-runtime-status-label"]');
    expect(minimalLabel.text()).toBe("执行工具: 运行 · 运行全量单元测试 cargo test");
    expect(minimalLabel.attributes("title")).toBe("执行工具: 运行 · 运行全量单元测试 cargo test");
  });

  it("filters protocol placeholder descriptions and duplicate tool names in hideProcess mode", () => {
    const placeholderCases = [
      "Tool call in progress.",
      "Tool call finished with status ok.",
      "复合调用 当前待执行 3 个子调用。",
      "运行",
      "Run",
      "exec",
    ];

    for (const detail of placeholderCases) {
      const wrapper = mount(AgentRuntimeStatusBar, {
        props: {
          hideProcess: true,
          status: {
            mode: "executing_tool",
            label: "执行工具: 运行...",
            toolName: "exec",
            canonicalToolName: "Run",
            detail,
            startTime: null,
          },
        },
      });
      expect(wrapper.find('[data-testid="agent-runtime-status-label"]').text()).toBe("执行工具: 运行...");
    }
  });

  it("supports tool_drafting detail and does not leak detail on non-tool modes in hideProcess mode", () => {
    const draftingWrapper = mount(AgentRuntimeStatusBar, {
      props: {
        hideProcess: true,
        status: {
          mode: "tool_drafting",
          label: "准备调用工具: 读取...",
          toolName: "read_file",
          canonicalToolName: "Read",
          detail: "读取 Cargo.toml...",
          startTime: Date.now() - 1000,
        },
      },
    });
    expect(draftingWrapper.find('[data-testid="agent-runtime-status-label"]').text()).toBe(
      "准备调用工具: 读取 · 读取 Cargo.toml"
    );

    const retryingWrapper = mount(AgentRuntimeStatusBar, {
      props: {
        hideProcess: true,
        status: {
          mode: "retrying",
          label: "正在重试（1/3）...",
          detail: "网络超时",
          retryAttempt: 1,
          retryMax: 3,
          startTime: null,
        },
      },
    });
    expect(retryingWrapper.find('[data-testid="agent-runtime-status-label"]').text()).toBe("正在重试（1/3）...");
  });

  it("locks fixed height, line-height, and overflow across status transitions and retry action to prevent layout shift", async () => {
    const wrapper = mount(AgentRuntimeStatusBar, {
      props: {
        hideProcess: true,
        status: {
          mode: "thinking",
          label: "思考中...",
          startTime: Date.now() - 2000,
        },
        retryHint: null,
      },
    });

    const assertFixedGeometry = () => {
      const bar = wrapper.get('[data-testid="agent-runtime-status-bar"]');
      expect(bar.classes()).toContain("h-7");
      expect(bar.classes()).toContain("leading-5");
      expect(bar.classes()).toContain("overflow-hidden");
      expect(bar.classes()).toContain("pr-1");
      const label = wrapper.get('[data-testid="agent-runtime-status-label"]');
      expect(label.classes()).toContain("h-5");
      expect(label.classes()).toContain("leading-5");
    };

    assertFixedGeometry();

    // 切换到长工具描述（触发 fadingLabel 幽灵节点与 rise/fall 交接）
    await wrapper.setProps({
      status: {
        mode: "executing_tool",
        label: "执行工具: 运行...",
        toolName: "exec",
        canonicalToolName: "Run",
        detail: "npm run test:unit && cargo test --workspace",
        startTime: Date.now() - 4000,
      },
    });
    assertFixedGeometry();
    const ghost = wrapper.find(".runtime-status-label-fall");
    expect(ghost.exists()).toBe(true);
    expect(ghost.classes()).toContain("h-5");
    expect(ghost.classes()).toContain("leading-5");
    const elapsed = wrapper.find('[data-testid="agent-runtime-status-elapsed"]');
    expect(elapsed.exists()).toBe(true);
    expect(elapsed.classes()).toContain("h-5");
    expect(elapsed.classes()).toContain("leading-5");

    // 切换到带「重试」按钮的错误终态：按钮高度同样严格约束在 h-5，不撑高状态条
    await wrapper.setProps({
      status: {
        mode: "error",
        label: "上游连接超时，请稍后重试",
        startTime: null,
      },
      retryHint: {
        retryable: true,
        title: "重试本轮",
        reason: "timeout",
      },
    });
    assertFixedGeometry();
    const retryBtn = wrapper.get('[data-testid="agent-runtime-status-retry"]');
    expect(retryBtn.classes()).toContain("h-5");
    expect(retryBtn.classes()).toContain("leading-none");
  });
});

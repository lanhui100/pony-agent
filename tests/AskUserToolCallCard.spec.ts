import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { mount } from "@vue/test-utils";
import AskUserToolCallCard, { type AskUserToolCall } from "@/components/ask/AskUserToolCallCard.vue";
import { useAskStore } from "@/stores/ask";
import { isControlOutcomePendingPayload } from "@/lib/runtime/ask-tools";

describe("AskUserToolCallCard typed input IME & Enter guard", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
  });

  function createTool(): AskUserToolCall {
    return {
      id: "tool-1",
      toolName: "ask_user",
      canonicalToolName: "ask_user",
      displayNameZh: "向用户提问",
      callId: "call-ask-1",
      runId: "run-1",
      status: "running",
    };
  }

  function seedPendingAsk() {
    const askStore = useAskStore();
    askStore.pendingAsks = [
      {
        requestId: "req-1",
        sessionId: "s1",
        runId: "run-1",
        callId: "call-ask-1",
        prompt: "请补充目标环境",
        options: [],
        allowCustom: true,
        multiSelect: false,
        defaultValue: null,
        createdAt: 1000,
      } as any,
    ];
    const answerSpy = vi.spyOn(askStore, "answer").mockResolvedValue(true as any);
    return { askStore, answerSpy };
  }

  it("ignores Enter during IME composition and on empty input, submits non-empty Enter", async () => {
    const { answerSpy } = seedPendingAsk();
    const wrapper = mount(AskUserToolCallCard, {
      props: { tool: createTool() },
    });

    const input = wrapper.get('[data-testid="ask-user-typed-input"]');
    expect(input.attributes("placeholder")).toContain("Enter");

    // 空输入按 Enter 不提交
    await input.trigger("keydown.enter");
    expect(answerSpy).not.toHaveBeenCalled();

    // IME 组合中按 Enter 不提交
    await input.setValue("生产");
    await input.trigger("keydown", { key: "Enter", isComposing: true });
    await input.trigger("keydown", { key: "Enter", keyCode: 229 });
    expect(answerSpy).not.toHaveBeenCalled();

    // 正常 Enter 提交
    await input.trigger("keydown.enter");
    expect(answerSpy).toHaveBeenCalledTimes(1);
    expect(answerSpy).toHaveBeenCalledWith(expect.objectContaining({ requestId: "req-1" }), "生产");
  });

  it("renders waiting instead of error when output carries control_outcome_pending sentinel", () => {
    const tool: AskUserToolCall = {
      ...createTool(),
      status: "error",
      output: JSON.stringify({
        ok: false,
        error: {
          code: "control_outcome_pending",
          kind: "control_outcome_pending",
          message: "工具调用尚处于控制请求状态，尚未产生可供 provider 消费的终态结果。",
        },
      }),
    };
    const wrapper = mount(AskUserToolCallCard, { props: { tool } });
    expect(wrapper.find('[data-testid="ask-user-waiting"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="ask-user-error"]').exists()).toBe(false);
    expect(wrapper.text()).toContain("等待用户回答");
    expect(wrapper.text()).not.toContain("提问失败");
    wrapper.unmount();
  });

  it("still renders error when status is error with a real failure payload", () => {
    const tool: AskUserToolCall = {
      ...createTool(),
      status: "error",
      output: JSON.stringify({
        ok: false,
        error: {
          code: "invalid_arguments",
          message: "question 不能为空",
        },
      }),
    };
    const wrapper = mount(AskUserToolCallCard, { props: { tool } });
    expect(wrapper.find('[data-testid="ask-user-error"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="ask-user-waiting"]').exists()).toBe(false);
    expect(wrapper.text()).toContain("提问失败");
    wrapper.unmount();
  });

  it("renders settled done state instead of infinite spinner when turnActive is false", () => {
    const tool: AskUserToolCall = {
      ...createTool(),
      status: "error",
      result: {
        ok: false,
        error: { code: "control_outcome_pending", kind: "control_outcome_pending" },
      },
    };
    const wrapper = mount(AskUserToolCallCard, { props: { tool, turnActive: false } });
    expect(wrapper.find('[data-testid="ask-user-done"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="ask-user-waiting"]').exists()).toBe(false);
    expect(wrapper.find('[data-testid="ask-user-error"]').exists()).toBe(false);
    wrapper.unmount();
  });

  it("prefers interactive controls when matchingPending exists alongside control_outcome_pending", () => {
    seedPendingAsk();
    const tool: AskUserToolCall = {
      ...createTool(),
      status: "error",
      output: JSON.stringify({
        ok: false,
        error: { code: "control_outcome_pending", kind: "control_outcome_pending" },
      }),
    };
    const wrapper = mount(AskUserToolCallCard, { props: { tool, turnActive: false } });
    expect(wrapper.find('[data-testid="ask-user-typed-input"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="ask-user-error"]').exists()).toBe(false);
    wrapper.unmount();
  });

  it("detects control_outcome_pending inside composite batch results for parent & child settled state", () => {
    const compositePayload = JSON.stringify({
      ok: false,
      status: "partial",
      results: [
        {
          index: 0,
          tool: "ask_user",
          error: { code: "control_outcome_pending", message: "等待用户回答" },
          output: { ok: false, error: { code: "control_outcome_pending" } },
        },
        {
          index: 1,
          tool: "workspace_read_file",
          error: { code: "not_started", message: "not started" },
        },
      ],
    });
    expect(isControlOutcomePendingPayload(compositePayload)).toBe(true);
    expect(
      isControlOutcomePendingPayload(
        JSON.stringify({
          ok: false,
          status: "error",
          results: [{ index: 0, error: { code: "invalid_arguments" } }],
        }),
      ),
    ).toBe(false);

    const pendingChildTool: AskUserToolCall = {
      ...createTool(),
      status: "pending",
      output: JSON.stringify({
        ok: false,
        error: { code: "control_outcome_pending", message: "等待用户回答" },
      }),
    };
    const wrapper = mount(AskUserToolCallCard, { props: { tool: pendingChildTool, turnActive: false } });
    expect(wrapper.find('[data-testid="ask-user-done"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="ask-user-waiting"]').exists()).toBe(false);
    wrapper.unmount();
  });
});

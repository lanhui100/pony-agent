import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { mount } from "@vue/test-utils";
import AskUserToolCallCard, { type AskUserToolCall } from "@/components/ask/AskUserToolCallCard.vue";
import { useAskStore } from "@/stores/ask";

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
});

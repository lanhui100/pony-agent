import { afterEach, describe, expect, it, vi } from "vitest";
import { computed, effectScope, ref } from "vue";
import { useStreamingPresentationState } from "@/lib/useStreamingPresentationState";
import type { ChatMessage } from "@/types/runtime";

function createAssistantMessage(content: string): ChatMessage {
  return {
    id: "assistant-1",
    turnId: "turn-1",
    role: "assistant",
    content,
    status: "pending",
    tokenCount: null,
    reasoningContent: null,
    modelName: null,
    toolName: null,
    detail: null,
    durationSeconds: null,
    errorDetail: null,
  };
}

describe("useStreamingPresentationState reactive scope budget caching", () => {
  afterEach(() => {
    window.localStorage.removeItem("pony-agent.stream-render.release-chars");
    vi.unstubAllGlobals();
  });

  it("caches reveal budget inside an effectScope, refreshes on custom/storage events, and detaches on dispose", () => {
    vi.stubGlobal("matchMedia", vi.fn().mockReturnValue({ matches: false }));
    window.localStorage.setItem("pony-agent.stream-render.release-chars", "2");
    const messages = ref<ChatMessage[]>([createAssistantMessage("abcdefghij")]);
    const scope = effectScope();
    const state = scope.run(() => useStreamingPresentationState(computed(() => messages.value)))!;

    state.syncStreamingPresentationState();
    expect(state.assistantDisplayContent(messages.value[0]!)).toHaveLength(2);

    window.localStorage.setItem("pony-agent.stream-render.release-chars", "5");
    window.dispatchEvent(new Event("streaming-render-config-changed"));
    state.syncStreamingPresentationState();
    expect(state.assistantDisplayContent(messages.value[0]!)).toHaveLength(7);

    scope.stop();
    window.dispatchEvent(new Event("streaming-render-config-changed"));
    window.dispatchEvent(new Event("storage"));
  });
});

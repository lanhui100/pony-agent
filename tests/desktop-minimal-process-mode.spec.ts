import { computed, ref } from "vue";
import { describe, expect, it } from "vitest";
import { useWorkspaceTurnEvents } from "@/components/home-workspace/useWorkspaceTurnEvents";
import type { TurnBucket } from "@/components/chat/WorkspaceTurnItem.vue";
import type { ChatMessage, TraceTimelineEntry } from "@/types/runtime";

function makeMessage(partial: Partial<ChatMessage> & Pick<ChatMessage, "id" | "role" | "content">): ChatMessage {
  return {
    turnId: "turn-1",
    status: "done",
    tokenCount: null,
    ...partial,
  };
}

function createHarness(options: {
  showReasoningContent: boolean;
  hideProcess: boolean;
  activeTurnId?: string | null;
  traceEntries?: TraceTimelineEntry[];
}) {
  const userMsg = makeMessage({ id: "u-1", role: "user", content: "诊断 pony_clean" });
  const readTool = makeMessage({
    id: "t-read",
    role: "tool",
    toolName: "read_file",
    canonicalToolName: "Read",
    displayNameZh: "读取文件",
    detail: "Cargo.toml",
    content: "ok",
  });
  const askTool = makeMessage({
    id: "t-ask",
    role: "tool",
    toolName: "ask_user",
    canonicalToolName: "Ask",
    displayNameZh: "询问",
    detail: "是否继续？",
    content: "",
    callId: "call-ask-1",
  });
  const assistantMsg = makeMessage({
    id: "a-1",
    role: "assistant",
    content: "诊断完成，发现 3 个问题。",
    reasoning: "先分析目录结构再定位问题。",
  });

  const turn: TurnBucket = {
    turnId: "turn-1",
    user: userMsg,
    assistant: assistantMsg,
    tools: [readTool, askTool],
    mergedTools: [],
    systemNotices: [],
  };

  const messages = ref<ChatMessage[]>([userMsg, readTool, askTool, assistantMsg]);
  const turns = computed(() => [turn]);
  const traceTimeline = ref<TraceTimelineEntry[]>(options.traceEntries ?? []);
  const activeTurnId = ref<string | null>(options.activeTurnId === undefined ? "turn-1" : options.activeTurnId);
  const showReasoningContent = ref(options.showReasoningContent);
  const hideProcess = ref(options.hideProcess);
  const streamingRenderOptimizationDisabled = ref(false);

  const composable = useWorkspaceTurnEvents({
    messages,
    turns,
    traceTimeline,
    activeTurnId,
    showReasoningContent,
    hideProcess,
    streamingRenderOptimizationDisabled,
    isLastTurn: computed(() => () => true),
    lastTrustedTraceTimelineByTurnId: new Map(),
    latestTraceForTurn: (turnId) => (turnId === 'turn-1' && traceTimeline.value.length ? { phase: 'completed', traceTimeline: traceTimeline.value } as never : null),
    isAssistantStreaming: () => false,
    isAssistantReasoningStreaming: () => false,
    shouldUseOptimizedAssistantStreaming: () => false,
    shouldShowReasoningBlock: (msg) =>
      Boolean(msg && !hideProcess.value && showReasoningContent.value && msg.reasoning?.trim()),
    assistantHasVisibleContent: (msg) => Boolean(msg?.content?.trim()),
    assistantReasoning: (msg) => msg?.reasoning ?? "",
    assistantDisplayedReasoning: (msg) => msg?.reasoning ?? "",
    assistantDisplayedReasoningFade: () => "",
    assistantDisplayContent: (msg) => msg?.content ?? "",
  });

  return { turn, showReasoningContent, hideProcess, activeTurnId, ...composable };
}

describe("Desktop minimal process mode (hideProcess & default hidden reasoning)", () => {
  it("hides reasoning by default while keeping regular tools and assistant content in standard mode", () => {
    const { turn, turnEventsByTurnId } = createHarness({
      showReasoningContent: false,
      hideProcess: false,
    });
    const events = turnEventsByTurnId.value.get(turn.turnId) ?? [];

    expect(events.some((e) => e.kind === "reasoning")).toBe(false);
    expect(events.filter((e) => e.kind === "tools")).toHaveLength(2);
    expect(events.some((e) => e.kind === "content")).toBe(true);
  });

  it("hides reasoning and non-interactive tools in minimal process mode while keeping Ask cards and assistant content", () => {
    const { turn, turnEventsByTurnId } = createHarness({
      showReasoningContent: true,
      hideProcess: true,
    });
    const events = turnEventsByTurnId.value.get(turn.turnId) ?? [];

    // 极简模式下即使 showReasoningContent=true 也隐藏思考块
    expect(events.some((e) => e.kind === "reasoning")).toBe(false);
    // 普通工具被隐藏，但交互式 Ask 工具必须穿透保留，防止卡死
    const toolEvents = events.filter((e) => e.kind === "tools");
    expect(toolEvents).toHaveLength(1);
    expect(toolEvents[0]?.kind === "tools" && toolEvents[0].tools[0]?.toolName).toBe("ask_user");
    // 正式正文完整保留
    expect(events.some((e) => e.kind === "content")).toBe(true);
    // 底层 turn.tools 数据保持完整（纯渲染层过滤）
    expect(turn.tools).toHaveLength(2);
  });

  it("invalidates turnEventCache and updates completed/non-active turns when toggling hideProcess", () => {
    const { turn, hideProcess, turnEventsByTurnId } = createHarness({
      showReasoningContent: true,
      hideProcess: false,
      activeTurnId: null,
    });

    // 首次读取命中并填充非活跃轮次缓存
    const initial = turnEventsByTurnId.value.get(turn.turnId) ?? [];
    expect(initial.some((e) => e.kind === "reasoning")).toBe(true);
    expect(initial.filter((e) => e.kind === "tools")).toHaveLength(2);

    // 切换开启极简过程：必须失效缓存并隐藏思考与普通工具
    hideProcess.value = true;
    const minimal = turnEventsByTurnId.value.get(turn.turnId) ?? [];
    expect(minimal.some((e) => e.kind === "reasoning")).toBe(false);
    expect(minimal.filter((e) => e.kind === "tools")).toHaveLength(1);
    expect(minimal.some((e) => e.kind === "content")).toBe(true);

    // 切换关闭极简过程：必须再次失效缓存并恢复完整过程
    hideProcess.value = false;
    const restored = turnEventsByTurnId.value.get(turn.turnId) ?? [];
    expect(restored.some((e) => e.kind === "reasoning")).toBe(true);
    expect(restored.filter((e) => e.kind === "tools")).toHaveLength(2);
  });

  it("hides reasoning and regular tools on multi-hop modelEntries trace timeline path", () => {
    const traceEntries: TraceTimelineEntry[] = [
      {
        sequence: 1,
        kind: "call_model",
        title: "Model Call",
        status: "done",
        reasoningContent: "来自多跳 trace 的真实思考内容",
        text: "诊断完成，发现 3 个问题。",
      } as unknown as TraceTimelineEntry,
    ];

    const { turn, hideProcess, turnEventsByTurnId } = createHarness({
      showReasoningContent: true,
      hideProcess: true,
      activeTurnId: null,
      traceEntries,
    });

    const minimal = turnEventsByTurnId.value.get(turn.turnId) ?? [];
    expect(minimal.some((e) => e.kind === "reasoning")).toBe(false);
    expect(minimal.filter((e) => e.kind === "tools")).toHaveLength(1);
    expect(minimal.some((e) => e.kind === "content")).toBe(true);

    hideProcess.value = false;
    const full = turnEventsByTurnId.value.get(turn.turnId) ?? [];
    const reasoningEvent = full.find((e) => e.kind === "reasoning");
    expect(reasoningEvent?.kind).toBe("reasoning");
    if (reasoningEvent?.kind === "reasoning") {
      expect(reasoningEvent.reasoningContent).toContain("来自多跳 trace 的真实思考内容");
    }
    expect(full.filter((e) => e.kind === "tools")).toHaveLength(2);
  });
});

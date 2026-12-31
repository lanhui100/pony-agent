// 从 HomeWorkspace.vue 拆出的轮次时间线与工具/模型事件投影 composable
import { computed, type ComputedRef, type Ref } from "vue";
import { isControlOutcomePendingPayload } from "@/lib/runtime/ask-tools";
import type { ChatMessage, TraceTimelineEntry, TurnTraceRecord } from "@/types/runtime";
import { extractErrorMessage } from "@/lib/error-utils";
import { isSimpleTextContent } from "@/lib/markdown";
import { isAskToolName } from "@/lib/runtime/ask-tools";
import type {
  AgentTurnEvent,
  MergedToolCall,
  TurnBucket
} from "@/components/chat/WorkspaceTurnItem.vue";

const terminalTracePhases = new Set(["completed", "failed", "cancelled"]);

export interface WorkspaceTurnEventsDeps {
  messages: Ref<ChatMessage[]>;
  turns: ComputedRef<TurnBucket[]>;
  traceTimeline: Ref<TraceTimelineEntry[]>;
  activeTurnId: Ref<string | null>;
  showReasoningContent: Ref<boolean>;
  hideProcess?: Ref<boolean>;
  streamingRenderOptimizationDisabled: Ref<boolean>;
  isLastTurn: ComputedRef<(turnId: string) => boolean>;
  lastTrustedTraceTimelineByTurnId: Map<string, TraceTimelineEntry[]>;
  latestTraceForTurn: (turnId: string) => TurnTraceRecord | null;
  isAssistantStreaming: (message: ChatMessage | null) => boolean;
  isAssistantReasoningStreaming: (message: ChatMessage | null) => boolean;
  shouldUseOptimizedAssistantStreaming: (message: ChatMessage | null) => boolean;
  shouldShowReasoningBlock: (message: ChatMessage | null) => boolean;
  assistantHasVisibleContent: (message: ChatMessage | null) => boolean;
  assistantReasoning: (message: ChatMessage | null) => string;
  assistantDisplayedReasoning: (message: ChatMessage | null) => string;
  assistantDisplayedReasoningFade: (message: ChatMessage | null) => string;
  assistantDisplayContent: (message: ChatMessage | null) => string;
}

export function useWorkspaceTurnEvents(deps: WorkspaceTurnEventsDeps) {
  const {
    messages,
    turns,
    traceTimeline,
    activeTurnId: activeTurnIdRef,
    showReasoningContent,
    hideProcess,
    streamingRenderOptimizationDisabled,
    isLastTurn,
    lastTrustedTraceTimelineByTurnId,
    latestTraceForTurn,
    isAssistantStreaming,
    isAssistantReasoningStreaming,
    shouldUseOptimizedAssistantStreaming,
    shouldShowReasoningBlock,
    assistantHasVisibleContent,
    assistantReasoning,
    assistantDisplayedReasoning,
    assistantDisplayedReasoningFade,
    assistantDisplayContent,
  } = deps;

  function extractDescription(detail: string | null | undefined): string {
    return detail?.split("\n")[0]?.trim() ?? "";
  }

  function extractToolDescription(tool: Pick<ChatMessage, "detail" | "content" | "status">): string {
    if (tool.status === "error" && !isControlOutcomePendingPayload(tool.content)) {
      return extractErrorMessage(tool.content)
        || extractErrorMessage(tool.detail)
        || extractDescription(tool.detail)
        || extractDescription(tool.content);
    }

    return extractDescription(tool.detail);
  }

  function toolMergeKey(tool: Pick<ChatMessage, "canonicalToolName" | "toolName" | "displayNameZh">) {
    return tool.canonicalToolName?.trim() || tool.toolName?.trim() || tool.displayNameZh?.trim() || "";
  }

  function mergeToolCalls(tools: ChatMessage[]): MergedToolCall[] {
    return tools.map((tool) => ({
      id: tool.id,
      toolName: tool.toolName ?? "",
      canonicalToolName: tool.canonicalToolName ?? null,
      displayNameZh: tool.displayNameZh ?? null,
      mergeKey: toolMergeKey(tool),
      description: extractToolDescription(tool),
      status:
        tool.status === "error" && isControlOutcomePendingPayload(tool.content)
          ? "pending"
          : (tool.status ?? "done"),
      durationSeconds: tool.durationSeconds ?? null,
      count: 1,
      callId: tool.callId ?? null,
      argumentsText: tool.argumentsText ?? null,
      output: tool.content || null
    }));
  }

  function messageIndexInTurn(message: ChatMessage | null) {
    if (!message) {
      return Number.POSITIVE_INFINITY;
    }

    const index = messages.value.findIndex((item) => item.id === message.id);
    return index >= 0 ? index : Number.POSITIVE_INFINITY;
  }

  function canonicalTraceKind(entry: TraceTimelineEntry) {
    if (entry.kind === "model") {
      return "call_model";
    }
    if (entry.kind === "tool") {
      return "call_tool";
    }
    return entry.kind;
  }

  function traceToolMatchKey(entry: TraceTimelineEntry) {
    return entry.toolActivities
      ?.flatMap((activity) => [activity.canonicalToolName?.trim(), activity.name?.trim()])
      .filter((value): value is string => Boolean(value)) ?? [entry.label?.trim()].filter((value): value is string => Boolean(value));
  }

  function traceSequencesForToolMessages(tools: ChatMessage[], traceTimeline: TraceTimelineEntry[]) {
    const toolEntries = traceTimeline
      .filter((entry) => canonicalTraceKind(entry) === "call_tool")
      .sort((left, right) => left.sequence - right.sequence);
    const claimedActivityKeys = new Set<string>();
    const claimedLabelEntryIndexes = new Set<number>();
    const sequenceByMessageId = new Map<string, number>();

    for (const tool of tools) {
      const toolIdSuffix = tool.id.startsWith(`tool-${tool.turnId}-`)
        ? tool.id.slice(`tool-${tool.turnId}-`.length)
        : tool.id;
      for (const entry of toolEntries) {
        const activity = entry.toolActivities?.find(
          (candidate) =>
            !claimedActivityKeys.has(`${entry.id}:${candidate.id}`) &&
            (candidate.id === toolIdSuffix || `tool-${tool.turnId}-${candidate.id}` === tool.id)
        );
        if (activity) {
          claimedActivityKeys.add(`${entry.id}:${activity.id}`);
          sequenceByMessageId.set(tool.id, entry.sequence);
          break;
        }
      }
    }

    for (const tool of tools) {
      if (sequenceByMessageId.has(tool.id)) {
        continue;
      }
      const toolKey = toolMergeKey(tool).toLocaleLowerCase();
      if (!toolKey) {
        continue;
      }
      for (let index = 0; index < toolEntries.length; index++) {
        const entry = toolEntries[index]!;
        const activity = entry.toolActivities?.find(
          (candidate) =>
            !claimedActivityKeys.has(`${entry.id}:${candidate.id}`) &&
            [candidate.canonicalToolName, candidate.name]
              .filter((value): value is string => Boolean(value?.trim()))
              .some((value) => value.toLocaleLowerCase() === toolKey)
        );
        if (activity) {
          claimedActivityKeys.add(`${entry.id}:${activity.id}`);
          sequenceByMessageId.set(tool.id, entry.sequence);
          break;
        }
        if (
          !entry.toolActivities?.length &&
          !claimedLabelEntryIndexes.has(index) &&
          traceToolMatchKey(entry).some((entryToolKey) => entryToolKey.toLocaleLowerCase() === toolKey)
        ) {
          claimedLabelEntryIndexes.add(index);
          sequenceByMessageId.set(tool.id, entry.sequence);
          break;
        }
      }
    }

    return sequenceByMessageId;
  }

  function latestModelTraceEntry(traceTimeline: TraceTimelineEntry[]) {
    for (let index = traceTimeline.length - 1; index >= 0; index--) {
      const entry = traceTimeline[index]!;
      if (canonicalTraceKind(entry) === "call_model") {
        return entry;
      }
    }
    return null;
  }

  function modelTraceEntries(traceTimeline: TraceTimelineEntry[]) {
    return traceTimeline
      .filter((entry) => canonicalTraceKind(entry) === "call_model")
      .sort((left, right) => left.sequence - right.sequence);
  }

  // 纯只读函数：渲染路径不写任何共享状态。
  // lastTrustedTraceTimelineByTurnId 缓存的写入由 watch(traceTimeline) 负责，
  // 避免渲染期间修改可变 Map 产生时序竞态。
  function traceTimelineForTurn(turnId: string) {
    const activeTurnId = activeTurnIdRef.value?.trim() || null;
    if (activeTurnId === turnId && traceTimeline.value.length) {
      return traceTimeline.value;
    }

    const historicalTrace = latestTraceForTurn(turnId);
    const historicalTimeline = historicalTrace?.traceTimeline ?? [];
    if (historicalTimeline.length) {
      if (terminalTracePhases.has((historicalTrace?.phase ?? "").trim().toLowerCase())) {
        return historicalTimeline;
      }

      const cachedTimeline = lastTrustedTraceTimelineByTurnId.get(turnId);
      if (cachedTimeline?.length) {
        return cachedTimeline;
      }

      return historicalTimeline;
    }

    const cachedTimeline = lastTrustedTraceTimelineByTurnId.get(turnId);
    if (cachedTimeline?.length) {
      return cachedTimeline;
    }

    return [];
  }

  function isLatestModelEntry(entry: TraceTimelineEntry, modelEntries: TraceTimelineEntry[]) {
    return modelEntries[modelEntries.length - 1]?.id === entry.id;
  }

  function isStreamingModelEntry(turn: TurnBucket, entry: TraceTimelineEntry, modelEntries: TraceTimelineEntry[]) {
    return Boolean(
      turn.assistant &&
      isAssistantStreaming(turn.assistant) &&
      isLatestModelEntry(entry, modelEntries) &&
      activeTurnIdRef.value === turn.turnId
    );
  }

  function currentModelHopContent(
    cumulativeContent: string,
    entry: TraceTimelineEntry,
    modelEntries: TraceTimelineEntry[],
    selectContent: (modelEntry: TraceTimelineEntry) => string,
    completeCumulativeContent = cumulativeContent
  ) {
    const currentIndex = modelEntries.findIndex((modelEntry) => modelEntry.id === entry.id);
    if (currentIndex <= 0) {
      return cumulativeContent;
    }

    const completedContents = modelEntries.slice(0, currentIndex).map(selectContent);
    const completedStartIndex = completedPrefixIndex(completedContents, completeCumulativeContent);
    const completedPrefix =
      completedStartIndex >= 0 ? completedContents.slice(completedStartIndex).join("") : "";
    if (!completedPrefix) {
      return cumulativeContent;
    }
    if (cumulativeContent.startsWith(completedPrefix)) {
      return cumulativeContent.slice(completedPrefix.length);
    }
    if (cumulativeContent.length <= completedPrefix.length) {
      return "";
    }
    if (
      completeCumulativeContent.startsWith(completedPrefix) &&
      completedPrefix.startsWith(cumulativeContent)
    ) {
      return "";
    }
    return cumulativeContent.slice(completedPrefix.length);
  }

  // 查找 content 以"从某 index 开始的连续拼接"为前缀的 index（与 findIndex + slice(index).join("")
  // 语义一致，但避免每个候选都重新拼接字符串，消除 trace 推导链上的 O(n²) 分配）。
  function completedPrefixIndex(completedContents: string[], content: string): number {
    if (!content || completedContents.length === 0) {
      return -1;
    }
    const offsets: number[] = [];
    let total = 0;
    for (const part of completedContents) {
      offsets.push(total);
      total += part.length;
    }
    const joined = completedContents.join("");
    for (let index = 0; index < completedContents.length; index++) {
      const candidate = joined.slice(offsets[index]);
      if (candidate.length > 0 && content.startsWith(candidate)) {
        return index;
      }
    }
    return -1;
  }

  function cleanHopText(text: string): string {
    if (!text) return "";
    return text.replace(/^[\r\n]+/, "").replace(/[\r\n]+$/, "");
  }

  /**
   * wave-pds-3 §1：**流式正文**的块边界语义依赖尾随空行。
   *
   * `splitMarkdownBlocks` 用「空行」判定「当前块已闭合、内容可移入 stableHtml」；而 `cleanHopText`
   * 会把尾随换行一并剥掉，于是渲染层永远看不到「块已闭合」，`[data-stream-tail]` 在块闭合帧
   * 无法归零（契约 §1：「存在未闭合尾巴文本时 =1；否则 =0」）。
   *
   * 故流式正文只剥**前导**换行（前导空行会让首块凭空多出间距），保留尾随换行 —— 对渲染结果
   * 无影响（`marked` 会忽略尾随空行），只为把「块是否闭合」这一位信息透到渲染层。
   */
  function cleanStreamingHopText(text: string): string {
    if (!text) return "";
    return text.replace(/^[\r\n]+/, "");
  }

  function modelEntryReasoningContent(
    turn: TurnBucket,
    entry: TraceTimelineEntry,
    modelEntries: TraceTimelineEntry[]
  ) {
    if (isStreamingModelEntry(turn, entry, modelEntries)) {
      const reasoning = assistantDisplayedReasoning(turn.assistant);
      const currentReasoning = currentModelHopContent(
        reasoning,
        entry,
        modelEntries,
        (modelEntry) => modelEntry.reasoningContent ?? ""
      );
      return cleanHopText(currentReasoning);
    }

    const traceReasoning = entry.reasoningContent ?? "";
    if (traceReasoning.trim()) {
      return cleanHopText(traceReasoning);
    }

    if (turn.assistant && isLatestModelEntry(entry, modelEntries)) {
      const reasoning = assistantReasoning(turn.assistant);
      return cleanHopText(reasoning);
    }

    return "";
  }

  function modelEntryContent(
    turn: TurnBucket,
    entry: TraceTimelineEntry,
    modelEntries: TraceTimelineEntry[]
  ) {
    if (isStreamingModelEntry(turn, entry, modelEntries)) {
      const completeContent = turn.assistant?.content ?? "";
      const content = shouldUseOptimizedAssistantStreaming(turn.assistant)
        ? assistantDisplayContent(turn.assistant)
        : completeContent;
      const currentContent = currentModelHopContent(
        content,
        entry,
        modelEntries,
        (modelEntry) => modelEntry.text ?? "",
        completeContent
      );
      // wave-pds-3：流式帧保留尾随换行（块闭合位信息透给 MarkdownRenderer 的尾巴切分）。
      return cleanStreamingHopText(currentContent);
    }

    const traceText = entry.text ?? "";
    if (traceText.trim()) {
      return cleanHopText(traceText);
    }

    if (turn.assistant && isLatestModelEntry(entry, modelEntries)) {
      return cleanHopText(turn.assistant.content);
    }

    return "";
  }

  function modelEventKey(
    prefix: "reasoning" | "content",
    assistant: ChatMessage,
    entry: TraceTimelineEntry,
    index = 0
  ) {
    return index === 0
      ? `${prefix}-${assistant.id}`
      : `${prefix}-${assistant.id}-hop-${index}-${entry.id}`;
  }

  function streamingReasoningFade(reasoningContent: string, assistant: ChatMessage) {
    const fade = assistantDisplayedReasoningFade(assistant);
    return fade && reasoningContent.endsWith(fade) ? fade : "";
  }

  function streamingReasoningStable(reasoningContent: string, assistant: ChatMessage) {
    const fade = streamingReasoningFade(reasoningContent, assistant);
    return fade ? reasoningContent.slice(0, -fade.length) : reasoningContent;
  }

  function agentTurnEvents(turn: TurnBucket): AgentTurnEvent[] {
    const turnTraceTimeline = traceTimelineForTurn(turn.turnId);
    const modelEntry = latestModelTraceEntry(turnTraceTimeline);
    const modelEntries = modelTraceEntries(turnTraceTimeline);
    const assistantOrder = messageIndexInTurn(turn.assistant);
    const modelOrder = modelEntry?.sequence ?? assistantOrder;
    const toolTraceSequenceByMessageId = traceSequencesForToolMessages(turn.tools, turnTraceTimeline);
    const processHidden = Boolean(hideProcess?.value);
    const events: AgentTurnEvent[] = [];

    if (turn.assistant && modelEntries.length > 0) {
      let entryIndex = 0;
      for (const entry of modelEntries) {
        const streaming = isStreamingModelEntry(turn, entry, modelEntries);
        const reasoningContent = !processHidden && showReasoningContent.value
          ? modelEntryReasoningContent(turn, entry, modelEntries)
          : "";
        if (reasoningContent.trim()) {
          events.push({
            kind: "reasoning",
            key: modelEventKey("reasoning", turn.assistant, entry, entryIndex),
            order: entry.sequence - 0.2,
            assistant: turn.assistant,
            reasoningContent,
            streaming
          });
        }

        const content = modelEntryContent(turn, entry, modelEntries);
        // wave-64 §2 F2：失败轮已产出的正文照常渲染（不再按错误态抑制正文）。
        if (content.trim()) {
          events.push({
            kind: "content",
            key: modelEventKey("content", turn.assistant, entry, entryIndex),
            order: entry.sequence,
            assistant: turn.assistant,
            content,
            streaming
          });
        }
        entryIndex++;
      }
    } else if (!processHidden && turn.assistant && shouldShowReasoningBlock(turn.assistant)) {
      const fallbackReasoning = cleanHopText(assistantDisplayedReasoning(turn.assistant));
      if (fallbackReasoning.trim()) {
        // 无 model trace 时展示权重以 assistant 数组下标为锚点：
        // 工具无条件锚定在 assistantOrder - 0.1（见下方 toolOrder 回退分支），
        // 故 reasoning 取 assistantOrder - 0.2，保证 Reasoning < Tools < 正文。
        events.push({
          kind: "reasoning",
          key: `reasoning-${turn.assistant.id}`,
          order: Number.isFinite(modelOrder) ? modelOrder - 0.2 : assistantOrder - 0.2,
          assistant: turn.assistant,
          reasoningContent: fallbackReasoning,
          streaming: isAssistantReasoningStreaming(turn.assistant)
        });
      }
    }

    for (let toolIdx = 0; toolIdx < turn.tools.length; toolIdx++) {
      const tool = turn.tools[toolIdx]!;
      if (processHidden && !isAskToolName(tool.toolName ?? "")) {
        continue;
      }
      const traceSequence = toolTraceSequenceByMessageId.get(tool.id) ?? null;
      let toolOrder: number;

      if (traceSequence != null) {
        // 有 call_tool trace 链接：保持多 hop 交错顺序（不变量：Reasoning < Tools < 正文）。
        toolOrder = traceSequence + toolIdx * 0.001;
      } else if (modelEntries.length > 0) {
        // 无 trace 链接但存在 model hop：锚定到最后一个 model 条目的正文之前，
        // 使工具不依赖数组下标即可稳定落在正文之上。
        const lastModelSequence = modelEntries[modelEntries.length - 1]!.sequence;
        toolOrder = lastModelSequence - 0.1 + toolIdx * 0.001;
      } else {
        // 无 trace 链接且无 model hop：无条件锚定到正文之前；
        // assistant 尚未创建（assistantOrder === Infinity）时回退到有限顺序，避免 Infinity 碰撞。
        toolOrder = Number.isFinite(assistantOrder)
          ? assistantOrder - 0.1 + toolIdx * 0.001
          : toolIdx * 0.001;
      }

      events.push({
        kind: "tools",
        key: `tools-${tool.id}`,
        order: toolOrder,
        tools: mergeToolCalls([tool])
      });
    }

    // Wave-59 F1：`waiting` 事件已删除 —— 「思考中」的唯一指示由底部状态条承载
    // （workspace-runtime-status-slot），不再向事件流注入三点动画条目。

    if (
      modelEntries.length === 0 &&
      turn.assistant &&
      assistantHasVisibleContent(turn.assistant)
    ) {
      const rawContent = shouldUseOptimizedAssistantStreaming(turn.assistant)
        ? assistantDisplayContent(turn.assistant)
        : turn.assistant.content;
      const streamingContent = isAssistantStreaming(turn.assistant);
      // wave-pds-3：只有在**会走 markdown 渲染路径**时才保留尾随换行（块闭合位信息透给
      // MarkdownRenderer 的尾巴切分）。纯文本快路径（`whitespace-pre-wrap` 直接渲染）保持原样，
      // 否则尾随空行会在流式期渲染成底部空行、完成帧又被剥掉 ⇒ 收尾回撤。
      const keepsTrailingNewlines = streamingContent && !isSimpleTextContent(rawContent);
      const cleanedContent = keepsTrailingNewlines
        ? cleanStreamingHopText(rawContent)
        : cleanHopText(rawContent);
      if (cleanedContent.trim()) {
        events.push({
          kind: "content",
          key: `content-${turn.assistant.id}`,
          order: modelOrder,
          assistant: turn.assistant,
          content: cleanedContent,
          streaming: streamingContent
        });
      }
    }

    // 后台子任务/队友结算时间线系统提示：
    // - 无 user 气泡的空闲唤醒/仅通知轮置于最上方（Lead 汇总回复之前，过滤非有限 order）；
    // - 运行中软注入轮严格落在最新工具之后、下一跳思考/正文之前，避免插在 Hop2 reasoning 与 content 中间。
    const systemNotices = turn.systemNotices ?? [];
    if (systemNotices.length > 0) {
      const finiteOrders = events.map((e) => e.order).filter(Number.isFinite);
      const finiteToolOrders = events
        .filter((e) => e.kind === "tools")
        .map((e) => e.order)
        .filter(Number.isFinite);
      const maxToolOrder = finiteToolOrders.length > 0 ? Math.max(...finiteToolOrders) : null;

      let baseSystemOrder: number;
      if (!turn.user) {
        const minOrder = finiteOrders.length > 0 ? Math.min(...finiteOrders) : 0;
        baseSystemOrder = minOrder - 0.5;
      } else if (modelEntries.length > 0) {
        const lastModelSequence = modelEntries[modelEntries.length - 1]!.sequence;
        if (maxToolOrder != null && maxToolOrder >= lastModelSequence) {
          baseSystemOrder = maxToolOrder + 0.05;
        } else {
          // 落在上一跳工具之后、下一跳 reasoning (lastModelSequence - 0.2) 之前
          baseSystemOrder = lastModelSequence - 0.25;
        }
      } else if (maxToolOrder != null) {
        baseSystemOrder = maxToolOrder + 0.05;
      } else if (Number.isFinite(assistantOrder)) {
        baseSystemOrder = assistantOrder - 0.05;
      } else {
        baseSystemOrder = 0;
      }

      for (let noticeIdx = 0; noticeIdx < systemNotices.length; noticeIdx++) {
        const notice = systemNotices[noticeIdx]!;
        const text = notice.content.trim();
        if (!text) continue;
        events.push({
          kind: "system",
          key: `system-${notice.id}`,
          order: baseSystemOrder + noticeIdx * 0.001,
          text
        });
      }
    }

    // wave-64 §2 F2：不再向事件流注入 `error` 条目 —— 消息区的「错误详情」折叠面板已移除，
    // 错误明细改由唯一的状态消息（`agentRuntimeStatus.mode === "error"`）与右侧 Trace 承载。

    const orderedEvents = events.sort((left, right) => {
      if (left.order !== right.order) {
        return left.order - right.order;
      }
      return left.key.localeCompare(right.key);
    });

    return orderedEvents;
  }

  // 主对话渲染与 trace 渲染解耦：agentTurnEvents 的推导结果按 turn 缓存，
  // 避免 traceTimeline/turnTraceHistory 每次变化都对所有 turn 全量重推导
  // （traceTimelineForTurn + modelTraceEntries + 多 hop 内容拼接）。
  // 只缓存非活跃 turn：流式中的 turn 内容持续变化且多 hop content 结构复杂，
  // 增量更新易破坏 hop 语义，直接全量重算。
  const turnEventCache = new Map<
    string,
    { timelineRef: TraceTimelineEntry[] | null; signature: string; events: AgentTurnEvent[] }
  >();

  function buildTurnEventSignature(
    turn: TurnBucket,
    showReasoning: boolean,
    processHidden: boolean,
    activeTurnId: string | null,
    streamingRenderOptimized: boolean
  ) {
    const assistant = turn.assistant;
    const assistantPart = assistant
      ? `${assistant.id}:${assistant.status ?? ""}:${assistant.content.length}:${assistant.reasoningContent?.length ?? ""}:${assistant.modelName ?? ""}`
      : "-";
    const toolsPart = turn.tools
      .map((tool) =>
        `${tool.id}:${tool.status ?? ""}:${tool.durationSeconds ?? ""}:${tool.content?.length ?? 0}:${tool.detail?.length ?? 0}:${tool.toolName ?? ""}:${tool.callId ?? ""}:${tool.argumentsText?.length ?? 0}`
      )
      .join(",");
    const systemPart = (turn.systemNotices ?? [])
      .map((notice) => `${notice.id}:${notice.content.length}`)
      .join(",");
    return [
      turn.turnId,
      turn.user?.id ?? "-",
      assistantPart,
      toolsPart,
      systemPart,
      `sr:${showReasoning}`,
      `hp:${processHidden}`,
      `at:${activeTurnId ?? ""}`,
      `last:${isLastTurn.value(turn.turnId)}`,
      `opt:${streamingRenderOptimized}`
    ].join("|");
  }

  const turnEventsByTurnId = computed(() => {
    const eventsByTurnId = new Map<string, AgentTurnEvent[]>();
    const activeTurnId = activeTurnIdRef.value?.trim() || null;
    const showReasoning = showReasoningContent.value;
    const processHidden = Boolean(hideProcess?.value);
    const streamingRenderOptimized = !streamingRenderOptimizationDisabled.value;

    for (const turn of turns.value) {
      const isActiveStreaming =
        activeTurnId === turn.turnId || turn.assistant?.status === "pending";
      if (!isActiveStreaming) {
        const signature = buildTurnEventSignature(turn, showReasoning, processHidden, activeTurnId, streamingRenderOptimized);
        const timeline = traceTimelineForTurn(turn.turnId);
        const cached = turnEventCache.get(turn.turnId);
        if (cached && cached.signature === signature && cached.timelineRef === timeline) {
          eventsByTurnId.set(turn.turnId, cached.events);
          continue;
        }
        const events = agentTurnEvents(turn);
        turnEventCache.set(turn.turnId, { timelineRef: timeline, signature, events });
        eventsByTurnId.set(turn.turnId, events);
        continue;
      }
      eventsByTurnId.set(turn.turnId, agentTurnEvents(turn));
    }
    return eventsByTurnId;
  });

  return {
    turnEventCache,
    turnEventsByTurnId,
    traceTimelineForTurn,
    mergeToolCalls,
    extractToolDescription,
    agentTurnEvents,
    streamingReasoningFade,
    streamingReasoningStable
  };
}

<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, shallowReactive, watch } from "vue";
import type { ComponentPublicInstance } from "vue";
import { storeToRefs } from "pinia";
import { ArrowDown, RotateCcw } from "lucide-vue-next";
import type { ChatMessage, ConversationCheckpointEntry, HistoryNode, TraceTimelineEntry } from "@/types/runtime";
import { useRuntimeStore } from "@/stores/runtime";
import { SHOW_REASONING_STORAGE_KEY, useSettingsStore } from "@/stores/settings";
import { useTimelineAutoScroll } from "@/lib/useTimelineAutoScroll";
import { isWorkspaceScrollDebugEnabled } from "@/lib/runtime/utils";
import { useStreamingPresentationState } from "@/lib/useStreamingPresentationState";
import { isSimpleTextContent } from "@/lib/markdown";

import ScrollArea from "@/components/ui/ScrollArea.vue";
import { isAskToolName } from "@/lib/runtime/ask-tools";
import WorkspaceTurnItem, {
  type CheckpointRollbackAction,
  type TurnBucket
} from "@/components/chat/WorkspaceTurnItem.vue";
import WorkspaceComposer from "@/components/chat/WorkspaceComposer.vue";
import ComposerTelemetryBar from "@/components/chat/ComposerTelemetryBar.vue";
import { useTraceProjection } from "@/composables/useTraceProjection";
import QueuedMessagesBubble from "@/components/chat/QueuedMessagesBubble.vue";
import AgentRuntimeStatusBar from "@/components/chat/AgentRuntimeStatusBar.vue";
import TurnDial from "@/components/chat/TurnDial.vue";
import ShortcutsHelpModal from "@/components/ShortcutsHelpModal.vue";
import { useWorkspaceTurnEvents } from "@/components/home-workspace/useWorkspaceTurnEvents";
import { useWorkspaceCommandsAndShortcuts } from "@/components/home-workspace/useWorkspaceCommandsAndShortcuts";

const props = withDefaults(
  defineProps<{
    rightSidebarOpen?: boolean;
  }>(),
  {
    rightSidebarOpen: false
  }
);

const {
  contextDisplayTokens: composerContextDisplayTokens,
  currentContextWindowTokens: composerContextWindowTokens,
  sessionCacheHitRatio: composerCacheHitRatio,
  sessionTokenGenerationSpeed: composerTokenGenerationSpeed,
  tokenSpeedDebugInfo: composerTokenSpeedDebugInfo
} = useTraceProjection({ liveTurnEnabled: ref(true) });

const SYNTHETIC_KEEP_NODE_PREFIX = "synthetic-keep-";

const runtimeStore = useRuntimeStore();
const settingsStore = useSettingsStore();
const runtimeStoreSessionList = storeToRefs(runtimeStore).sessionList;
const showShortcutsModal = ref(false);

const {
  conversationCheckpointEntries,
  draftMessage,
  historyNodes,
  isSubmitting,
  messages,
  pendingQueuedMessages,
  activeTurnId,
  agentRuntimeStatus,
  failedTurnRetry,
  phase,
  sessionId,
  sessionOperation,
  traceTimeline,
  turnTraceHistory
} = storeToRefs(runtimeStore);

/**
 * P2-7：失败轮一键续跑（等价于用户输入「继续」）。
 *
 * 不可重试的失败（配额 / 鉴权 / 未知）由 store 内的判定直接返回 `false`，
 * 状态行此时不渲染按钮 ⇒ 这里无需重复判断。
 */
async function handleResumeFailedTurn() {
  await runtimeStore.retryLastTurn();
}

function isTransientSessionOverview(session: {
  title?: string | null;
  summary: string;
  turnCount: number;
  updatedAtMs: number;
  lastReferencedFile?: string | null;
}) {
  return (
    session.title === "新对话" &&
    session.summary === "发送第一条消息后保存到历史" &&
    session.turnCount === 0 &&
    session.updatedAtMs === 0 &&
    session.lastReferencedFile == null
  );
}

const showReasoningContent = ref(settingsStore.effectiveShowReasoningContent);
const hideProcess = ref(false);
const workspaceContentColumnRef = ref<HTMLElement | null>(null);
const ROLLBACK_PROGRESS_MIN_VISIBLE_MS = 0;
const rollbackInFlight = ref<{ turnId: string; action: CheckpointRollbackAction } | null>(null);
const rollbackProgressStyle = ref<Record<string, string | undefined>>({});
const optimisticRollbackTurnId = ref<string | null>(null);
const rollbackExitingTurnIds = ref<Set<string>>(new Set());

const timelineScrollAreaRef = ref<{
  scrollToBottom: (behavior?: ScrollBehavior) => void;
  viewportEl: HTMLElement | null;
} | null>(null);
const scrollAnchorRef = ref<HTMLElement | null>(null);
const composerShellRef = ref<HTMLElement | null>(null);
const latestUserMessageRef = ref<HTMLElement | null>(null);
const latestAgentMessageRef = ref<HTMLElement | null>(null);
// wave-60 §C8：双击 Esc 的纯判定状态机（窗口 `stop_sequence_ms=500`，可注入语义与 Rust 侧一致）。
// 上膛/命中只在这里判定，停止态本身由 store 的 `phase="stopping"` 单一真源承载。
const scrollToLatestHovered = ref(false);
let hoverDebounceTimer: ReturnType<typeof setTimeout> | null = null;
let streamingPresentationTimer: ReturnType<typeof setTimeout> | null = null;
const HIDE_PROCESS_STORAGE_KEY = "pony-agent.ui.hide-process";
const STREAM_RENDER_DISABLE_STORAGE_KEY = "pony-agent.stream-render.disable-optimization";
const STREAM_RENDER_CONFIG_CHANGED_EVENT = "pony:stream-render-config-changed";
const STREAMING_MARKDOWN_FOLLOW_DISTANCE_PX = 96;
// wave-pds-3 §4：释放节拍 60ms → 33ms（≈30Hz）。平滑感的另一半由 MarkdownRenderer 的
// 尾巴遮罩浮现（§3.1）承担；`DEFAULT_REVEAL_BUDGET.charsPerTick` 保持 4 不动（契约 v3 裁定 ①）。
const STREAMING_PRESENTATION_TICK_MS = 33;
const COMPOSER_BUFFER_PX = 220;
// 悬浮顶栏高度（h-11 = 44px）：用于消息滚动定位与内容区顶部避让，使消息既能从毛玻璃顶栏下方穿过，又不会在首屏/跳转时被遮挡。
const FLOATING_HEADER_HEIGHT_PX = 44;
// 底部输入浮层与最新消息/状态行之间的安全阅读留白（px）
const COMPOSER_CLEARANCE_PX = 24;
// 底部状态行固定高度（pt-2 8px + h-7 28px = 36px）：状态行挂载/卸载时从下方 composer 缓冲等量扣减，
// 保证消息流内容列总高度零变化，避免触发 ResizeObserver 重排或贴底 scrollTop 夹紧跳动。
const RUNTIME_STATUS_ROW_HEIGHT_PX = 36;
const measuredComposerOverlayHeight = ref(0);
let composerOverlayResizeObserver: ResizeObserver | null = null;
const streamDebugState = shallowReactive<Record<string, unknown>>({});
const streamingRenderOptimizationDisabled = ref(false);
const lastTrustedTraceTimelineByTurnId = new Map<string, TraceTimelineEntry[]>();

const activeTurnIdForDial = ref<string | null>(null);

/**
 * 收集时间线里已渲染的轮次节点（按 DOM 顺序 = 会话顺序）。
 * 优先从内容列取（真实视口与单测视口都能覆盖到），退化到滚动视口。
 */
function getTimelineTurnElements(): HTMLElement[] {
  const root = workspaceContentColumnRef.value ?? resolveTimelineViewport();
  if (!root) {
    return [];
  }
  return Array.from(root.querySelectorAll<HTMLElement>("[data-turn-id]"));
}

/** 把视口平滑滚动到指定轮次节点，并同步拨盘激活轮。 */
function scrollToTurnElement(targetTurnEl: HTMLElement) {
  const viewport = resolveTimelineViewport();
  if (!viewport) return;

  const turnId = targetTurnEl.getAttribute("data-turn-id");
  if (turnId) {
    activeTurnIdForDial.value = turnId;
  }
  const targetTop = targetTurnEl.offsetTop - (FLOATING_HEADER_HEIGHT_PX + 16);
  viewport.scrollTo({
    top: Math.max(0, targetTop),
    behavior: "smooth"
  });
}

function handleSelectDialTurn(turnId: string) {
  const targetTurnEl = getTimelineTurnElements().find(
    (el) => el.getAttribute("data-turn-id") === turnId
  );
  if (!targetTurnEl) return;
  scrollToTurnElement(targetTurnEl);
}

/** Alt+↑ / Alt+↓：在相邻轮次之间跳转（首尾夹取，不越界）。 */
function handleNavigateTurn(direction: -1 | 1) {
  const turnElements = getTimelineTurnElements();
  if (turnElements.length === 0) return;

  const currentId = activeTurnIdForDial.value;
  let currentIndex = currentId
    ? turnElements.findIndex((el) => el.getAttribute("data-turn-id") === currentId)
    : turnElements.length - 1;
  if (currentIndex < 0) {
    currentIndex = turnElements.length - 1;
  }

  const targetIndex = Math.min(
    turnElements.length - 1,
    Math.max(0, currentIndex + direction)
  );
  const targetTurnEl = turnElements[targetIndex];
  if (!targetTurnEl) return;

  scrollToTurnElement(targetTurnEl);
  emitTimelineScrollDebug("keyboard-nav:turn", {
    direction: direction < 0 ? "prev" : "next",
    fromTurnId: currentId ?? null,
    toTurnId: targetTurnEl.getAttribute("data-turn-id"),
    fromIndex: currentIndex,
    toIndex: targetIndex,
    turnCount: turnElements.length
  });
}

/** Ctrl/Cmd+T：平滑滚动到会话顶部（滚动事件会视为用户意图，暂停自动跟随）。 */
function handleTimelineScrollToTop() {
  const viewport = resolveTimelineViewport();
  if (!viewport) return;
  viewport.scrollTo({ top: 0, behavior: "smooth" });
  emitTimelineScrollDebug("keyboard-nav:scroll-to-top");
}

/**
 * Ctrl/Cmd+B：复用“滚动到最新”的既有收口（清未读 + 恢复自动跟随），
 * 不另起一套到底逻辑，保证与按钮行为单一真源。
 */
function handleTimelineScrollToBottom() {
  emitTimelineScrollDebug("keyboard-nav:scroll-to-bottom");
  handleScrollToBottom();
}

function updateActiveTurnFromViewport() {
  const viewport = resolveTimelineViewport();
  if (!viewport) return;

  const turnElements = viewport.querySelectorAll("[data-turn-id]");
  if (turnElements.length === 0) return;

  const viewportRect = viewport.getBoundingClientRect();
  const thresholdY = viewportRect.top + 80;

  let currentTurnId: string | null = null;
  for (let i = 0; i < turnElements.length; i++) {
    const el = turnElements[i] as HTMLElement;
    const rect = el.getBoundingClientRect();
    if (rect.top <= thresholdY && rect.bottom > viewportRect.top) {
      currentTurnId = el.getAttribute("data-turn-id");
    }
  }

  if (!currentTurnId && turnElements.length > 0) {
    const firstRect = (turnElements[0] as HTMLElement).getBoundingClientRect();
    if (firstRect.top > thresholdY) {
      currentTurnId = turnElements[0]!.getAttribute("data-turn-id");
    } else {
      currentTurnId = turnElements[turnElements.length - 1]!.getAttribute("data-turn-id");
    }
  }

  if (currentTurnId) {
    activeTurnIdForDial.value = currentTurnId;
  }
}

function resolveTimelineViewport(): HTMLElement | null {
  const viewport = timelineScrollAreaRef.value?.viewportEl ?? null;
  return typeof HTMLElement !== "undefined" && viewport instanceof HTMLElement ? viewport : null;
}

function collectTimelineScrollMetrics() {
  return timelineAutoScroll.collectMetrics();
}

function setLatestTurnElementRef(
  targetRef: { value: HTMLElement | null },
  element: Element | ComponentPublicInstance | null,
  turnId: string
) {
  if (!isLastTurn.value(turnId)) {
    if (element == null) {
      targetRef.value = null;
    }
    return;
  }

  // 守卫：WebView 拆除 / 非 DOM 环境（SSR、v8 插桩单测）下 `HTMLElement` 可能不存在，
  // 裸 `instanceof` 会抛 ReferenceError（未捕获错误），故先判类型存在再做 instanceof。
  targetRef.value =
    typeof HTMLElement !== "undefined" && element instanceof HTMLElement ? element : null;
}

function setLatestUserMessageRef(element: Element | ComponentPublicInstance | null, turnId: string) {
  setLatestTurnElementRef(latestUserMessageRef, element, turnId);
}

function getLatestUserMessageElement() {
  return latestUserMessageRef.value;
}

function setLatestAgentMessageRef(element: Element | ComponentPublicInstance | null, turnId: string) {
  setLatestTurnElementRef(latestAgentMessageRef, element, turnId);
}

function getLatestAgentMessageElement() {
  return latestAgentMessageRef.value;
}

function updateStreamDebugReveal(patch: Record<string, unknown>) {
  // PA-117：关闭态不得写入 streamDebugState（markdown render-complete 路径也经此函数）
  if (!isWorkspaceScrollDebugEnabled()) {
    return;
  }
  Object.assign(streamDebugState, patch);
}

function emitTimelineScrollDebug(event: string, patch: Record<string, unknown> = {}) {
  // PA-117：关闭态下 console / 诊断缓冲 / streamDebugState 该通道全部停用，
  // 且不得为构造 payload 触发布局读数（collectMetrics 会读 rect）。
  if (!isWorkspaceScrollDebugEnabled()) {
    return;
  }
  const payload = {
    event,
    at: Date.now(),
    ...collectTimelineScrollMetrics(),
    ...patch
  };
  updateStreamDebugReveal(payload);
  if (typeof window !== "undefined") {
    const debugWindow = window as typeof window & {
      __ponyScrollDebugBuffer?: Array<Record<string, unknown>>;
      __ponyScrollDebugLatest?: Record<string, unknown>;
    };
    const nextBuffer = [...(debugWindow.__ponyScrollDebugBuffer ?? []), payload].slice(-200);
    debugWindow.__ponyScrollDebugBuffer = nextBuffer;
    debugWindow.__ponyScrollDebugLatest = payload;
  }
  console.info("[workspace-scroll]", payload);
}

const turns = computed<TurnBucket[]>(() => {
  const buckets = new Map<string, TurnBucket>();

  for (const message of messages.value) {
    if (message.role === "system" && !message.content.trim()) {
      continue;
    }
    const bucket = buckets.get(message.turnId) ?? {
      turnId: message.turnId,
      user: null,
      assistant: null,
      tools: [],
      mergedTools: [],
      systemNotices: []
    };

    if (message.role === "user") {
      bucket.user = message;
    } else if (message.role === "assistant") {
      bucket.assistant = message;
    } else if (message.role === "system") {
      if (message.content.trim()) {
        bucket.systemNotices ??= [];
        bucket.systemNotices.push(message);
      }
    } else if (message.toolName || message.detail || message.content) {
      bucket.tools.push(message);
    }

    buckets.set(message.turnId, bucket);
  }

  for (const bucket of buckets.values()) {
    bucket.mergedTools = mergeToolCalls(bucket.tools);
  }

  if (buckets.size === 0 && hasVisibleHistorySession.value && latestFailedTrace.value) {
    const failedTrace = latestFailedTrace.value;
    const errorSummary = latestFailedTraceSummary.value;
    buckets.set(failedTrace.turnId, {
      turnId: failedTrace.turnId,
      user: null,
      assistant: {
        id: `failed-trace-${failedTrace.turnId}`,
        turnId: failedTrace.turnId,
        role: "assistant",
        content: errorSummary,
        status: "error",
        modelName: failedTrace.providerName && failedTrace.providerModel
          ? `${failedTrace.providerName}/${failedTrace.providerModel}`
          : failedTrace.providerName ?? failedTrace.providerModel ?? null,
        errorDetail: errorSummary
      },
      tools: [],
      mergedTools: []
    });
  }

  return Array.from(buckets.values());
});

/**
 * 契约 C5：子会话视图的分流判据（单一真源 = `runtimeStore.subSessionTarget`）。
 * - 子智能体：只读（轮次由主会话派发，用户不能直接续聊）；
 * - 队友：可发送（经 `team_send_message`），输入区保持可用。
 */
const subSessionTarget = computed(() => runtimeStore.subSessionTarget);
const subSessionIsReadOnly = computed(() => subSessionTarget.value?.kind === "subagent");
const subSessionKindLabel = computed(() =>
  subSessionTarget.value?.kind === "subagent" ? "子智能体" : "团队成员"
);
const subSessionStatusLabel = computed(() => {
  const status = subSessionTarget.value?.status?.trim().toLowerCase() ?? "";
  switch (status) {
    case "running":
      return "运行中";
    case "waiting_approval":
      return "等待审批";
    case "active":
      return "活跃";
    case "provisioning":
      return "启动中";
    case "completed":
      return "已完成";
    case "failed":
      return "失败";
    case "interrupted":
      return "已中断";
    case "inactive":
      return "已空闲";
    default:
      return subSessionTarget.value?.status || "未知";
  }
});

const visibleTurns = computed<TurnBucket[]>(() => {
  const cutoffTurnId = optimisticRollbackTurnId.value;
  if (!cutoffTurnId) {
    return turns.value;
  }

  const cutoffIndex = turns.value.findIndex((turn) => turn.turnId === cutoffTurnId);
  if (cutoffIndex < 0) {
    return turns.value;
  }

  return turns.value.slice(0, cutoffIndex);
});

const latestVisibleTurnLayoutSignature = computed(() => {
  const latestTurn = visibleTurns.value[visibleTurns.value.length - 1] ?? null;
  if (!latestTurn) {
    return "";
  }
  return [
    latestTurn.turnId,
    latestTurn.user ? `user:${latestTurn.user.id}` : "user:-",
    latestTurn.assistant ? `assistant:${latestTurn.assistant.id}:${latestTurn.assistant.status ?? "done"}` : "assistant:-",
    `events:${agentTurnEvents(latestTurn).map((event) => {
      if (event.kind === "tools") {
        return `tools:${event.tools.map((tool) => `${tool.id}:${tool.description}`).join(",")}`;
      }
      return `${event.kind}:${event.key}`;
    }).join(",")}`
  ].join("|");
});

const hasVisibleHistorySession = computed(() =>
  runtimeStoreSessionList.value.some(
    (session) =>
      session.conversationId === runtimeStore.sessionId &&
      !isTransientSessionOverview(session)
  )
);
const isEmptyWorkspace = computed(() =>
  visibleTurns.value.length === 0 && rollbackExitingTurnIds.value.size === 0
);
const isLastTurn = computed(() => {
  const t = visibleTurns.value;
  if (t.length === 0) {
    return () => true;
  }

  const lastTurnId = t[t.length - 1]!.turnId;
  return (turnId: string) => turnId === lastTurnId;
});
const latestFailedTrace = computed(() => {
  const traces = [...turnTraceHistory.value].reverse();
  return traces.find((trace) => trace.phase === "failed" || Boolean(trace.error)) ?? null;
});
const latestFailedTraceSummary = computed(() => {
  const trace = latestFailedTrace.value;
  if (!trace) {
    return "";
  }

  return (
    trace.error?.trim() ||
    trace.sessionSummary?.trim() ||
    trace.traceTimeline?.find((entry) => entry.error?.trim())?.error?.trim() ||
    "运行失败"
  );
});

const checkpointEntries = computed(() => conversationCheckpointEntries.value ?? []);

const checkpointEntryByTurnId = computed(() => {
  const lookup = new Map<string, ConversationCheckpointEntry>();
  for (const entry of checkpointEntries.value) {
    if (!lookup.has(entry.turnId)) {
      lookup.set(entry.turnId, entry);
    }
  }
  return lookup;
});

const historyNodeById = computed(() => {
  const lookup = new Map<string, HistoryNode>();
  for (const node of historyNodes.value) {
    lookup.set(node.nodeId, node);
  }
  return lookup;
});

const canUndoLastTurn = computed(() => {
  // 契约 C5：只读子会话（subagent）视图不允许撤回 —— 撤回会改写子智能体的历史，
  // 而那是只读视角（review note：Ctrl/Cmd+Z 曾能直接撤销子会话轮次）。
  if (subSessionIsReadOnly.value) {
    return false;
  }
  const latestTurn = turns.value[turns.value.length - 1] ?? null;
  return (
    Boolean(latestTurn?.turnId && checkpointEntryForTurn(latestTurn.turnId)) &&
    !isSubmitting.value &&
    !sessionOperation.value &&
    !rollbackInFlight.value
  );
});

const undoShortcutLabel = computed(() => {
  if (typeof navigator !== "undefined" && navigator.platform.toLowerCase().includes("mac")) {
    return "Cmd+Z";
  }

  return "Ctrl+Z";
});

const latestMessageRole = computed<ChatMessage["role"] | null>(() => {
  const latestMessage = messages.value[messages.value.length - 1] ?? null;
  return latestMessage?.role ?? null;
});

const latestTurnSignature = computed(() => {
  const latestMessage = messages.value[messages.value.length - 1] ?? null;
  if (!latestMessage) return "";
  return `${latestMessage.id}:${latestMessage.content.length}:${latestMessage.reasoningContent?.length ?? ""}`;
});

const messageIdentitySignature = computed(() =>
  messages.value.map((message) => `${message.id}:${message.turnId}:${message.role}`).join("|")
);

const {
  turnEventCache,
  turnEventsByTurnId,
  mergeToolCalls,
  agentTurnEvents,
  streamingReasoningFade,
  streamingReasoningStable
} = useWorkspaceTurnEvents({
  messages,
  turns,
  traceTimeline,
  activeTurnId,
  showReasoningContent,
  hideProcess,
  streamingRenderOptimizationDisabled,
  isLastTurn,
  lastTrustedTraceTimelineByTurnId,
  latestTraceForTurn: (id) => latestTraceForTurn(id),
  isAssistantStreaming: (m) => isAssistantStreaming(m),
  isAssistantReasoningStreaming: (m) => isAssistantReasoningStreaming(m),
  shouldUseOptimizedAssistantStreaming: (m) => shouldUseOptimizedAssistantStreaming(m),
  shouldShowReasoningBlock: (m) => shouldShowReasoningBlock(m),
  assistantHasVisibleContent: (m) => assistantHasVisibleContent(m),
  assistantReasoning: (m) => assistantReasoning(m),
  assistantDisplayedReasoning: (m) => assistantDisplayedReasoning(m),
  assistantDisplayedReasoningFade: (m) => assistantDisplayedReasoningFade(m),
  assistantDisplayContent: (m) => assistantDisplayContent(m)
});

function assistantReasoning(message: ChatMessage | null) {
  return message?.reasoningContent ?? "";
}

function isAssistantReasoningStreaming(message: ChatMessage | null) {
  return message?.status === "pending";
}

const streamingPresentation = useStreamingPresentationState(messages);
const {
  syncStreamingPresentationState,
  assistantDisplayContent,
  assistantDisplayedReasoning,
  assistantDisplayedReasoningFade,
  assistantDisplayedReasoningFadeStyle,
  assistantDisplayedReasoningFadeKey
} = streamingPresentation;

function shouldShowReasoningBlock(message: ChatMessage | null) {
  if (!message || hideProcess.value || !showReasoningContent.value) {
    return false;
  }

  return assistantDisplayedReasoning(message).trim().length > 0;
}

function assistantHasVisibleContent(message: ChatMessage | null) {
  if (!message) {
    return false;
  }

  const visibleContent = shouldUseOptimizedAssistantStreaming(message)
    ? assistantDisplayContent(message)
    : message.content;
  return Boolean(visibleContent.trim());
}


function shouldShowAgentArticle(turn: TurnBucket) {
  // PA-118：agent 文章仅在“有可见内容 / 有可见推理 / 有工具”时渲染；
  // 取消回合（内容空、无推理、无工具）不渲染空 agent 壳/复制按钮行。
  // Wave-59 F1-3：等待首个信号（awaiting-first-signal）时同样返回 false ——
  // 该状态不渲染空 agent 壳（无 article、无 workspace-agent-actions），等待指示只在底部状态条。
  // wave-64 §2 F2：错误态不再是文章渲染条件（「错误详情」面板已移除，空正文不再渲染空壳）。
  const hasVisibleTools = hideProcess.value
    ? turn.tools.some((tool) => isAskToolName(tool.toolName ?? ""))
    : turn.tools.length > 0;
  if (hasVisibleTools || (turn.systemNotices?.length ?? 0) > 0) {
    return true;
  }
  if (!turn.assistant) {
    return false;
  }
  return (
    assistantHasVisibleContent(turn.assistant) ||
    shouldShowReasoningBlock(turn.assistant)
  );
}

function isAssistantStreaming(message: ChatMessage | null) {
  return message?.status === "pending";
}

const shouldShowAgentRuntimeStatus = computed(() => {
  return Boolean(agentRuntimeStatus.value);
});

const totalTailReservePx = computed(() => {
  if (measuredComposerOverlayHeight.value <= 0) {
    return COMPOSER_BUFFER_PX;
  }
  return Math.max(
    COMPOSER_BUFFER_PX,
    Math.ceil(measuredComposerOverlayHeight.value) + COMPOSER_CLEARANCE_PX + RUNTIME_STATUS_ROW_HEIGHT_PX
  );
});

const composerBufferHeightPx = computed(() =>
  shouldShowAgentRuntimeStatus.value && agentRuntimeStatus.value
    ? Math.max(0, totalTailReservePx.value - RUNTIME_STATUS_ROW_HEIGHT_PX)
    : totalTailReservePx.value
);

/**
 * 需求3优化：agent消息stream时，底部的状态消息无需显示。
 * 当有活跃工具执行/等待审批/会话操作/错误态时，保持可见；
 * 当处于纯回复/思考流式输出正文时，平滑隐藏底部状态条，避免与正在流式的内容视觉竞争和抖动。
 */
const isRuntimeStatusVisible = computed(() => {
  if (!agentRuntimeStatus.value) {
    return false;
  }

  // wave-60 §C7 / A2：stopping 是**进行中**态，其唯一可见载体就是状态条
  // （终态改由 wave-64 §2 F1 的 stopped 模式承载）。故不得被下方「正文流式时隐藏状态条」规则吞掉。
  if (phase.value === "stopping") {
    return true;
  }

  // wave-64 §2 F1：终态状态行（stopped / error）必须**常显**，位置固定在消息区末尾；
  // 不得被下方「正文流式时隐藏状态条」规则误吞（终态期间 assistant.status 已非 pending，
  // 但仍在此处显式短路，避免未来流式判据变化造成静默回归）。
  if (
    agentRuntimeStatus.value.mode === "stopped" ||
    agentRuntimeStatus.value.mode === "error"
  ) {
    return true;
  }

  // 会话全局操作（如切换中、初始化中）或错误态，必须显示
  if (sessionOperation.value) {
    return true;
  }

  // 工具执行或等待授权等高优先级交互模式，必须显示
  if (
    agentRuntimeStatus.value.mode === "executing_tool" ||
    agentRuntimeStatus.value.mode === "tool_drafting" ||
    agentRuntimeStatus.value.mode === "waiting_approval" ||
    agentRuntimeStatus.value.mode === "retrying"
  ) {
    return true;
  }

  const hasActiveToolActivity = runtimeStore.toolActivities.some(
    (activity) => activity.status === "running" || activity.status === "planned"
  );
  if (hasActiveToolActivity) {
    return true;
  }

  // Wave-59 F4（D-59-3）：以 hop 级流式类型（Store.activeStreamKind）判定可见性。
  // - "content"   ：本 hop 正文正在流式且已可见 ⇒ 隐藏（F4-3，沿用优化3）
  // - "reasoning" ：本 hop 仅思考流式 ⇒ 状态条承载唯一「思考中」指示，保持可见
  // - null        ：本 hop 尚无任何输出（如工具后的新 hop）⇒ 必须重新可见（F4-2 / RC8）
  // - undefined   ：未接线（既有夹具）⇒ 回退下方旧判据，保证 wave-14 三例语义不变（F4-4）
  // 仅在运行期生效：mode="info" 等非运行态不得被上一轮残留的 "content" 误隐藏。
  if (isSubmitting.value) {
    const activeStreamKind = runtimeStore.activeStreamKind;
    if (activeStreamKind === "content") {
      return false;
    }
    if (activeStreamKind === "reasoning" || activeStreamKind === null) {
      return true;
    }
  }

  // 检查最后一个可见轮次的 assistant 消息：如果正在 stream 且已有内容展示，则隐藏状态条
  const latestTurn = visibleTurns.value[visibleTurns.value.length - 1] ?? null;
  const assistant = latestTurn?.assistant ?? null;
  if (assistant && assistant.status === "pending") {
    const hasStreamingVisibleContent =
      assistantHasVisibleContent(assistant) || Boolean(assistant.content?.trim());
    if (hasStreamingVisibleContent) {
      return false;
    }
  }

  return true;
});

function hasPendingAssistantPresentationWork() {
  return messages.value.some((message) =>
    message.role === "assistant"
    && message.status === "pending"
    && assistantDisplayContent(message).length < message.content.length
  );
}

function stopStreamingPresentationTimer() {
  if (streamingPresentationTimer) {
    clearTimeout(streamingPresentationTimer);
    streamingPresentationTimer = null;
  }
}

function scheduleStreamingPresentationTimer() {
  // 已有定时器运行时不重复创建，避免快速 content 变动持续推迟 60ms tick
  if (streamingPresentationTimer) return;
  if (!hasPendingAssistantPresentationWork()) {
    return;
  }
  streamingPresentationTimer = setTimeout(() => {
    streamingPresentationTimer = null;
    syncStreamingPresentationState();
    scheduleStreamingPresentationTimer();
  }, STREAMING_PRESENTATION_TICK_MS);
}

function loadStreamingRenderConfig() {
  if (typeof window === "undefined") {
    streamingRenderOptimizationDisabled.value = false;
    return;
  }

  streamingRenderOptimizationDisabled.value =
    window.localStorage.getItem(STREAM_RENDER_DISABLE_STORAGE_KEY) === "true";
}

function handleStreamingRenderConfigChanged() {
  loadStreamingRenderConfig();
  scheduleStreamingPresentationTimer();
}

function shouldUseOptimizedAssistantStreaming(message: ChatMessage | null) {
  return Boolean(message && isAssistantStreaming(message) && !streamingRenderOptimizationDisabled.value);
}

const streamingRenderPathLock = new Map<string, boolean>();

function shouldUseMarkdownAssistantRendering(message: ChatMessage | null, content: string, streaming = false) {
  if (!message) {
    return false;
  }

  // Wave-59 F3-3 / RC5：非流式（完成态 / 非最新轮次的中间消息）时，若流式期间已锁定为「纯文本」，
  // **沿用同一条纯文本路径**（该路径自建 `.markdown-body` 承载节点），完成帧不替换承载节点。
  // 锁不删除：后续任意一次重推导都必须得到同一结论，否则会在 trace 更新时来回切换。
  // 注意：流式期间**不**短路，保留既有「检测到 markdown 语法即可平滑升级」的行为。
  //
  // Wave-59 A-59-2（审查裁决的**已批准例外**）：锁只在流式期有效。若 markdown 语法只在最后一个
  // delta 才出现（流式期始终被判为纯文本），完成态必须切回 markdown 渲染 —— 此时允许**一次**子树替换，
  // 因为「把 `**` / `|` 原样当纯文本显示」是正确性缺陷，优先级高于完成帧的节点身份（F3-3 在
  // markdown 路径上仍成立：该路径的 `.markdown-body` 全程由 MarkdownRenderer 常驻承载）。
  if (!streaming && !isAssistantStreaming(message)) {
    if (streamingRenderPathLock.get(message.id) === false && isSimpleTextContent(content)) {
      return false;
    }
    streamingRenderPathLock.delete(message.id);
    return true;
  }

  // 如果当前处于流式，但不是流式模式
  if (!shouldUseOptimizedAssistantStreaming(message)) {
    streamingRenderPathLock.delete(message.id);
    return false;
  }

  // 缓存锁定路径：如果已经升级为 Markdown 渲染，则锁定为 true 防止退回闪烁；
  // 但若此前为纯文本路径，当后续内容检测到 Markdown 语法时，允许平滑升级为 Markdown 渲染。
  if (streamingRenderPathLock.get(message.id) === true) {
    return true;
  }

  const useMarkdown = !isSimpleTextContent(message.content);
  streamingRenderPathLock.set(message.id, useMarkdown);
  return useMarkdown;
}

function latestTraceForTurn(turnId: string) {
  return [...turnTraceHistory.value].reverse().find((trace) => trace.turnId === turnId) ?? null;
}

// wave-64 §2 F2：`assistantErrorDetail` 与 `shouldRenderAssistantAsError` 已随消息区
// 「错误详情」折叠面板一并移除 —— 错误由唯一的状态消息与右侧 Trace 承载（本文件不再消费）。

function checkpointEntryForTurn(turnId: string) {
  return checkpointEntryByTurnId.value.get(turnId) ?? null;
}

function previousTurnIdForRollback(turnId: string) {
  const turnIndex = turns.value.findIndex((turn) => turn.turnId === turnId);
  if (turnIndex <= 0) {
    return null;
  }

  return turns.value[turnIndex - 1]?.turnId ?? null;
}

function resolveRollbackCheckoutNodeId(turnId: string, fallbackNodeId: string | null) {
  const latestTurn = turns.value[turns.value.length - 1] ?? null;
  const latestHeadNodeId = runtimeStore.branchHeadNodeId?.trim() || null;
  const latestHeadNode = latestHeadNodeId ? (historyNodeById.value.get(latestHeadNodeId) ?? null) : null;
  if (
    latestTurn?.turnId === turnId &&
    latestHeadNode &&
    latestHeadNode.turnId?.trim() === turnId
  ) {
    const latestParentNodeId = latestHeadNode.parentNodeId?.trim() || null;
    if (latestParentNodeId) {
      const latestParentNode = historyNodeById.value.get(latestParentNodeId) ?? null;
      // Only shortcut when the parent is a real, committed history node with a
      // concrete turnId.  If the parent is the empty root node (no turnId),
      // fall through to the original checkpoint / synthetic logic so the caller
      // still receives a synthetic-initial-like node when there is no meaningful
      // parent to roll back to.
      if (latestParentNode && latestParentNode.turnId?.trim()) {
        return latestParentNodeId;
      }
    }
  }

  const entryNodeId = fallbackNodeId ?? checkpointEntryForTurn(turnId)?.nodeId ?? null;
  if (!entryNodeId) {
    return null;
  }

  if (entryNodeId.startsWith("synthetic-")) {
    const previousTurnId = previousTurnIdForRollback(turnId);
    const previousEntryNodeId = previousTurnId ? checkpointEntryForTurn(previousTurnId)?.nodeId?.trim() : null;
    if (previousEntryNodeId && !previousEntryNodeId.startsWith("synthetic-")) {
      return previousEntryNodeId;
    }
    if (previousTurnId && previousEntryNodeId) {
      return `${SYNTHETIC_KEEP_NODE_PREFIX}${encodeURIComponent(previousTurnId)}`;
    }

    return `synthetic-initial-${turnId}`;
  }

  const entryNode = historyNodeById.value.get(entryNodeId) ?? null;
  const parentNodeId = entryNode?.parentNodeId?.trim() || null;
  if (parentNodeId) {
    return parentNodeId;
  }

  // No parent node means this is the first history node (first turn).
  // The backend always seeds a legacy root node as parent, so this path
  // should only be reached for sessions created before that migration.
  // Fall back to a synthetic initial-state node — the caller will handle
  // it by calling loadSessionState to reload the backend-truncated
  // (empty) snapshot.
  return `synthetic-initial-${turnId}`;
}

function checkoutNodeResetsToInitialState(nodeId: string) {
  if (nodeId.startsWith(SYNTHETIC_KEEP_NODE_PREFIX)) {
    return false;
  }
  if (nodeId.startsWith("synthetic-initial-")) {
    return true;
  }
  if (nodeId.startsWith("synthetic-")) {
    return true;
  }

  const targetNode = historyNodeById.value.get(nodeId) ?? null;
  return targetNode ? !targetNode.turnId?.trim() : false;
}

function markRollbackExitingTurns(turnId: string) {
  const cutoffIndex = turns.value.findIndex((turn) => turn.turnId === turnId);
  if (cutoffIndex < 0) {
    rollbackExitingTurnIds.value = new Set();
    return;
  }

  rollbackExitingTurnIds.value = new Set(
    turns.value.slice(cutoffIndex).map((turn) => turn.turnId)
  );
}

function clearRollbackExitingTurn(turnId: string | null) {
  if (!turnId || !rollbackExitingTurnIds.value.has(turnId)) {
    return;
  }

  const next = new Set(rollbackExitingTurnIds.value);
  next.delete(turnId);
  rollbackExitingTurnIds.value = next;
}

function handleTurnFlowAfterLeave(element: Element) {
  const turnId =
    typeof HTMLElement !== "undefined" && element instanceof HTMLElement
      ? element.dataset.turnId ?? null
      : null;
  clearRollbackExitingTurn(turnId);
}

async function scrollToRemainingConversationTail() {
  await nextTick();
  timelineScrollAreaRef.value?.scrollToBottom("smooth");
}

function updateRollbackProgressPosition() {
  if (typeof window === "undefined" || !rollbackInFlight.value) {
    rollbackProgressStyle.value = {};
    return;
  }

  const contentColumn = workspaceContentColumnRef.value;
  if (!contentColumn || typeof contentColumn.getBoundingClientRect !== "function") {
    rollbackProgressStyle.value = {};
    return;
  }

  const rect = contentColumn.getBoundingClientRect();
  rollbackProgressStyle.value = {
    left: `${rect.left + rect.width / 2}px`,
    top: `${rect.top + rect.height / 2}px`
  };
}

function updateFloatingUiPositions() {
  updateRollbackProgressPosition();
}

async function executeRollback(turnId: string, action: CheckpointRollbackAction) {
  if (rollbackInFlight.value) {
    console.warn("[rollback] already in flight, skipping");
    return;
  }

  const entry = checkpointEntryForTurn(turnId);
  const nodeId = resolveRollbackCheckoutNodeId(turnId, entry?.nodeId ?? null);

  if (!nodeId) {
    console.warn("[rollback] Cannot resolve parent nodeId for turn", turnId, {
      entry: entry ? { nodeId: entry.nodeId, turnId: entry.turnId, isLatest: entry.isLatest } : null,
      checkpointEntryByTurnIdKeys: [...checkpointEntryByTurnId.value.keys()]
    });
    runtimeStore.setSessionNotice("无法定位撤回节点，请刷新后重试");
    return;
  }

  // Capture the user's message content before truncation. When rolling
  // back to a previous turn, restore that content into the draft so it
  // can be edited and resent; initial-state rollback keeps the draft empty.
  const previousDraft = draftMessage.value;
  const sourceTurn = turns.value.find(t => t.turnId === turnId);
  const nextDraft = checkoutNodeResetsToInitialState(nodeId) ? "" : sourceTurn?.user?.content ?? "";

  // Fill draft immediately so the user sees their message restored.
  draftMessage.value = nextDraft;
  runtimeStore.setDraftMessage(nextDraft);
  const rollbackStartedAt = Date.now();
  let rollbackSucceeded = false;

  try {
    // Optimistically hide the rolled-back tail immediately while the backend
    // checkout and snapshot correction finish in the background.
    markRollbackExitingTurns(turnId);
    optimisticRollbackTurnId.value = turnId;
    rollbackInFlight.value = { turnId, action };
    void scrollToRemainingConversationTail();
    updateRollbackProgressPosition();
    void nextTick().then(() => updateRollbackProgressPosition());

    // With the backend always seeding a legacy root node, the synthetic
    // path should be unreachable in normal operation.  If reached (stale
    // data / legacy session), try to find the root node and checkout
    // through the backend; fall back to a local reset as a last resort.
    if (nodeId.startsWith(SYNTHETIC_KEEP_NODE_PREFIX)) {
      const keepTurnId = decodeURIComponent(nodeId.slice(SYNTHETIC_KEEP_NODE_PREFIX.length));
      if (!runtimeStore.rollbackToTurnBoundary(keepTurnId)) {
        runtimeStore.rollbackToInitialState();
      }
    } else if (!nodeId.startsWith("synthetic-")) {
      await runtimeStore.checkoutHistoryNode(nodeId, action, turnId);
    } else {
      const rootNode = runtimeStore.historyNodes.find((n) => !n.parentNodeId?.trim() && !n.turnId?.trim());
      if (rootNode) {
        await runtimeStore.checkoutHistoryNode(rootNode.nodeId, action, turnId);
      } else {
        runtimeStore.rollbackToInitialState();
      }
    }
    rollbackSucceeded = true;
  } catch (err) {
    console.error("[rollback] checkoutHistoryNode failed:", err);
    runtimeStore.setSessionNotice("撤回失败，已恢复原草稿，请稍后重试");
  } finally {
    const remainingProgressMs = ROLLBACK_PROGRESS_MIN_VISIBLE_MS - (Date.now() - rollbackStartedAt);
    if (remainingProgressMs > 0) {
      await new Promise<void>((resolve) => window.setTimeout(resolve, remainingProgressMs));
    }

    optimisticRollbackTurnId.value = null;
    rollbackInFlight.value = null;
    rollbackExitingTurnIds.value = new Set();

    // 成功时恢复目标轮次文案；失败时还原本轮撤回前的原草稿，避免静默丢失用户输入
    const finalDraft = rollbackSucceeded ? nextDraft : previousDraft;
    draftMessage.value = finalDraft;
    runtimeStore.setDraftMessage(finalDraft);
  }
}

async function confirmRollback(turnId: string, action: CheckpointRollbackAction) {
  await executeRollback(turnId, action);
}

function rollbackProgressLabel() {
  if (!rollbackInFlight.value) {
    return "";
  }

  return "撤回";
}

async function handleUndoLastTurn() {
  if (!canUndoLastTurn.value || rollbackInFlight.value) {
    console.warn("[undo] canUndoLastTurn false or rollbackInFlight in progress", {
      canUndo: canUndoLastTurn.value,
      rollbackInFlight: !!rollbackInFlight.value
    });
    return;
  }

  // The latest turn is the one being rolled back.
  // executeRollback will resolve the checkpoint to roll back TO via the turn's entry.
  const latestTurn = turns.value[turns.value.length - 1];
  if (!latestTurn?.turnId) {
    console.warn("[undo] no latest turn found, turns count:", turns.value.length);
    return;
  }

  console.warn("[undo] rolling back turn:", latestTurn.turnId, "available checkpoints:", checkpointEntries.value.length);
  await executeRollback(latestTurn.turnId, "transcript_only");
}

function teardownComposerOverlayObserver() {
  if (composerOverlayResizeObserver) {
    composerOverlayResizeObserver.disconnect();
    composerOverlayResizeObserver = null;
  }
}

function measureComposerOverlayHeight(overlayEl: HTMLElement | null) {
  if (!overlayEl) {
    measuredComposerOverlayHeight.value = 0;
    return;
  }
  const rectHeight = overlayEl.getBoundingClientRect().height;
  const fallbackHeight = overlayEl.offsetHeight || 0;
  const nextHeight = Number.isFinite(rectHeight) && rectHeight > 0 ? rectHeight : fallbackHeight;
  measuredComposerOverlayHeight.value = nextHeight > 0 ? Math.ceil(nextHeight) : 0;
}

function setComposerShellRef(element: unknown) {
  const shellEl =
    typeof HTMLElement !== "undefined" && element instanceof HTMLElement ? element : null;
  composerShellRef.value = shellEl;
  teardownComposerOverlayObserver();
  const overlayEl = shellEl?.parentElement ?? shellEl;
  measureComposerOverlayHeight(overlayEl);
  if (overlayEl && typeof ResizeObserver !== "undefined") {
    composerOverlayResizeObserver = new ResizeObserver(() => {
      measureComposerOverlayHeight(overlayEl);
    });
    composerOverlayResizeObserver.observe(overlayEl);
  }
}

function onShowReasoningContentChange(value: boolean) {
  showReasoningContent.value = value;
  void settingsStore.setShowReasoningContent(value);
}

function onHideProcessChange(value: boolean) {
  hideProcess.value = value;
}

function toggleHideProcessWithNotice() {
  hideProcess.value = !hideProcess.value;
  runtimeStore.setSessionNotice(
    hideProcess.value
      ? "已开启极简过程模式（仅显示状态与回复）"
      : "已关闭极简过程模式（显示完整工具过程）"
  );
}

const timelineAutoScroll = useTimelineAutoScroll({
  timelineScrollAreaRef,
  scrollAnchorRef,
  composerShellRef,
  workspaceContentColumnRef,
  isSubmitting,
  latestMessageRole,
  latestTurnSignature,
  latestVisibleTurnLayoutSignature,
  getLatestUserMessageElement,
  getLatestAgentMessageElement,
  showDebug: emitTimelineScrollDebug,
  isDebugEnabled: isWorkspaceScrollDebugEnabled,
  updateFloatingUiPositions,
  topInsetPx: FLOATING_HEADER_HEIGHT_PX + 12
});

const {
  showScrollToBottom,
  unreadCount,
  streamAutoFollowEnabled,
  handleScrollToBottom,
  handleMarkdownRenderComplete: handleTimelineMarkdownRenderComplete,
  handleLatestTurnSignatureChange,
  handleSubmittingChange,
  handleMessageCountChange
} = timelineAutoScroll;

const {
  handleComposerKeydown,
  handleWindowKeydown,
  handlePrimaryAction,
  resetStopSequence
} = useWorkspaceCommandsAndShortcuts({
  runtimeStore,
  isSubmitting,
  draftMessage,
  activeTurnId,
  agentRuntimeStatus,
  phase,
  sessionId,
  showShortcutsModal,
  handleUndoLastTurn,
  setAutoFollowEnabled: timelineAutoScroll.setAutoFollowEnabled,
  handleTimelineScrollToTop,
  handleTimelineScrollToBottom,
  handleNavigateTurn,
  toggleHideProcess: toggleHideProcessWithNotice
});

function handleMarkdownRenderComplete(payload: { contentLength: number; streaming: boolean }) {
  const scrollMetrics = payload.streaming ? collectTimelineScrollMetrics() : null;
  updateStreamDebugReveal({
    markdownRenderCompletedAt: Date.now(),
    markdownRenderContentLength: payload.contentLength,
    markdownRenderStreaming: payload.streaming,
    markdownRenderDistanceToBottom: scrollMetrics?.distanceToBottom ?? null,
    streamingRenderOptimized: !streamingRenderOptimizationDisabled.value
  });

  if (payload.streaming && !streamAutoFollowEnabled.value) {
    return;
  }

  if (
    payload.streaming
    && typeof scrollMetrics?.distanceToBottom === "number"
    && scrollMetrics.distanceToBottom > STREAMING_MARKDOWN_FOLLOW_DISTANCE_PX
  ) {
    return;
  }

  handleTimelineMarkdownRenderComplete(payload);
}

const scrollToLatestHoverClass = computed(() => {
  const w = unreadCount.value > 0 ? 'w-[145px]' : 'w-[110px]';
  return `${w} h-[34px] px-3 py-2 justify-start gap-1.5 bg-white text-stone-900 shadow-[0_4px_12px_rgba(0,0,0,0.12)]`;
});

function handleScrollToLatestMouseEnter() {
  if (hoverDebounceTimer) {
    clearTimeout(hoverDebounceTimer);
    hoverDebounceTimer = null;
  }
  scrollToLatestHovered.value = true;
}

function handleScrollToLatestMouseLeave() {
  hoverDebounceTimer = setTimeout(() => {
    scrollToLatestHovered.value = false;
    hoverDebounceTimer = null;
  }, 400);
}

let boundViewport: HTMLElement | null = null;

onMounted(() => {
  // B098/B105「UI 状态恢复」尚未实现：e3bfca93 只落了本调用而无 resetState 定义，
  // 运行期会抛 ReferenceError 打断挂载。此处按「挂载即初始态」处理，语义与未实现一致。
  if (typeof window !== "undefined") {
    try {
      if (typeof settingsStore.settings.showReasoningContent === "boolean") {
        showReasoningContent.value = settingsStore.settings.showReasoningContent;
      } else {
        showReasoningContent.value = window.localStorage.getItem(SHOW_REASONING_STORAGE_KEY) === "true";
      }
      hideProcess.value = window.localStorage.getItem(HIDE_PROCESS_STORAGE_KEY) === "true";
    } catch {
      // Ignore storage access errors in restricted webviews.
    }
    loadStreamingRenderConfig();
  }
  syncStreamingPresentationState();
  scheduleStreamingPresentationTimer();
  window.addEventListener("keydown", handleWindowKeydown);
  window.addEventListener("resize", updateFloatingUiPositions);
  boundViewport = resolveTimelineViewport();
  if (boundViewport) {
    boundViewport.addEventListener("scroll", updateActiveTurnFromViewport, { passive: true });
  }
  window.addEventListener("storage", handleStreamingRenderConfigChanged);
  window.addEventListener(STREAM_RENDER_CONFIG_CHANGED_EVENT, handleStreamingRenderConfigChanged);
});

onBeforeUnmount(() => {
  if (hoverDebounceTimer) clearTimeout(hoverDebounceTimer);
  stopStreamingPresentationTimer();
  teardownComposerOverlayObserver();
  window.removeEventListener("keydown", handleWindowKeydown);
  window.removeEventListener("resize", updateFloatingUiPositions);
  if (boundViewport) {
    boundViewport.removeEventListener("scroll", updateActiveTurnFromViewport);
    boundViewport = null;
  }
  window.removeEventListener("storage", handleStreamingRenderConfigChanged);
  window.removeEventListener(STREAM_RENDER_CONFIG_CHANGED_EVENT, handleStreamingRenderConfigChanged);
  // Wave-59 F3-3：渲染路径锁随组件生命周期清理（键为 message.id，跨会话不复用）。
  streamingRenderPathLock.clear();
});

watch(rollbackInFlight, () => {
  void nextTick().then(() => updateRollbackProgressPosition());
}, { flush: "post" });

watch(
  [latestTurnSignature, () => messages.value.length] as const,
  ([signature, newLen], [previousSignature, oldLen]) => {
    const countIncreased = oldLen != null && newLen > oldLen;
    if (newLen !== oldLen) {
      handleMessageCountChange(newLen, oldLen);
    }
    if (signature === previousSignature) {
      return;
    }
    syncStreamingPresentationState();
    scheduleStreamingPresentationTimer();
    // 新用户消息追加且自动跟随开启时，已由 handleMessageCountChange 统一触发 latest-user 跟随，
    // 避免同一 tick 内重复调用 queueScrollToLatestTurn；
    // 暂停态（streamAutoFollowEnabled === false）仍放行以更新 contentChangedSincePause 与空闲恢复逻辑。
    if (countIncreased && latestMessageRole.value === "user" && streamAutoFollowEnabled.value) {
      return;
    }
    handleLatestTurnSignatureChange(signature, previousSignature);
  },
  { flush: "pre" }
);

watch(
  messageIdentitySignature,
  (signature, previousSignature) => {
    if (signature === previousSignature) {
      return;
    }
    const visibleTurnIds = new Set(messages.value.map((message) => message.turnId));
    for (const turnId of lastTrustedTraceTimelineByTurnId.keys()) {
      if (!visibleTurnIds.has(turnId)) {
        lastTrustedTraceTimelineByTurnId.delete(turnId);
      }
    }
    for (const turnId of turnEventCache.keys()) {
      if (!visibleTurnIds.has(turnId)) {
        turnEventCache.delete(turnId);
      }
    }
    scheduleStreamingPresentationTimer();
  },
  { flush: "pre" }
);

// 渲染路径外维护"最后信任的 timeline"缓存（traceTimelineForTurn 为纯只读函数）。
// immediate：组件挂载时 store 的 traceTimeline 可能已有值，需要立即建立缓存。
watch(
  traceTimeline,
  (timeline) => {
    const activeTurnId = runtimeStore.activeTurnId?.trim() || null;
    if (activeTurnId && timeline.length) {
      lastTrustedTraceTimelineByTurnId.set(activeTurnId, timeline);
    }
  },
  { flush: "pre", immediate: true }
);

watch(
  () => settingsStore.settings.showReasoningContent,
  (value) => {
    if (typeof value === "boolean" && showReasoningContent.value !== value) {
      showReasoningContent.value = value;
    }
  }
);

watch(showReasoningContent, (value) => {
  if (typeof window !== "undefined") {
    try {
      window.localStorage.setItem(SHOW_REASONING_STORAGE_KEY, value ? "true" : "false");
    } catch {
      // Ignore storage write errors in restricted webviews.
    }
  }
});

watch(hideProcess, (value) => {
  if (typeof window !== "undefined") {
    try {
      window.localStorage.setItem(HIDE_PROCESS_STORAGE_KEY, value ? "true" : "false");
    } catch {
      // Ignore storage write errors in restricted webviews.
    }
  }
});

const STREAM_METRICS_STORAGE_KEY = "pony-agent.metrics.stream-sessions";
const MAX_STORED_SESSIONS = 50;

function collectStreamMetrics() {
  const viewport = resolveTimelineViewport();
  return {
    flushedAt: Date.now(),
    streamAutoFollowEnabled: streamAutoFollowEnabled.value,
    viewportScrollTop: viewport?.scrollTop ?? null,
    viewportScrollHeight: viewport?.scrollHeight ?? null,
    viewportClientHeight: viewport?.clientHeight ?? null,
    streamDebugState: { ...streamDebugState },
    streamingRenderOptimized: !streamingRenderOptimizationDisabled.value
  };
}

function flushStreamMetricsToStorage() {
  if (typeof window === "undefined") return;
  try {
    const raw = window.localStorage.getItem(STREAM_METRICS_STORAGE_KEY);
    const sessions: Array<Record<string, unknown>> = raw ? JSON.parse(raw) : [];
    sessions.push(collectStreamMetrics());
    window.localStorage.setItem(
      STREAM_METRICS_STORAGE_KEY,
      JSON.stringify(sessions.slice(-MAX_STORED_SESSIONS))
    );
  } catch {
    // Silently ignore storage errors
  }
}

watch(isSubmitting, (submitting, wasSubmitting) => {
  if (wasSubmitting && !submitting) {
    // 统计落盘是纯可观测性开销，延迟到下一事件循环执行，避免阻塞主对话完成帧
    window.setTimeout(() => flushStreamMetricsToStorage(), 0);
  }
  syncStreamingPresentationState();
  scheduleStreamingPresentationTimer();
  handleSubmittingChange(submitting, wasSubmitting);
});

// wave-60 §C8：身份（session/turn/generation）或流式态变化 ⇒ 上膛失效，避免跨轮误触发。
watch(
  () => [sessionId.value, activeTurnId.value, runtimeStore.activeTurnStartedAtMs ?? 0, isSubmitting.value] as const,
  () => {
    resetStopSequence();
  }
);
</script>

<template>
  <section class="relative flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden rounded-t-[0.6rem]">
    <Teleport to="body">
      <div
        v-if="rollbackInFlight"
        class="rollback-progress-overlay"
        :style="rollbackProgressStyle"
        data-testid="workspace-rollback-progress"
      >
        <div class="rollback-progress-card">
          <RotateCcw class="rollback-progress-icon h-4 w-4" />
          <span>{{ rollbackProgressLabel() }}</span>
        </div>
      </div>
    </Teleport>
    <!-- 契约 C5：子会话血缘条 —— 让「我现在看的是谁的子会话」与「怎么回去」始终可见。 -->
    <div
      v-if="subSessionTarget"
      class="mx-auto flex w-full max-w-[46.4rem] items-center gap-2 px-4 pt-14 sm:px-5"
      data-testid="subsession-lineage-bar"
    >
      <button
        type="button"
        class="inline-flex items-center gap-1 rounded-full border border-stone-200 bg-white/90 px-2.5 py-1 text-[11px] font-medium text-stone-600 transition hover:bg-stone-100"
        data-testid="subsession-lineage-back"
        @click="void runtimeStore.closeSubSessionView()"
      >
        ← 返回主会话
      </button>
      <span class="shrink-0 rounded-full bg-stone-100 px-2 py-0.5 text-[10px] text-stone-500">
        {{ subSessionKindLabel }}
      </span>
      <span class="min-w-0 flex-1 truncate text-[12px] font-medium text-stone-700" data-testid="subsession-lineage-title">
        {{ subSessionTarget.title }}
      </span>
      <span
        class="shrink-0 rounded-full px-2 py-0.5 text-[10px]"
        :class="subSessionIsReadOnly ? 'bg-amber-50 text-amber-700' : 'bg-emerald-50 text-emerald-700'"
        data-testid="subsession-lineage-status"
      >
        {{ subSessionStatusLabel }}{{ subSessionIsReadOnly ? " · 只读" : "" }}
      </span>
    </div>

    <div class="relative flex min-h-0 flex-1 flex-col">
      <Transition name="queue-dock-fade">
        <div
          v-if="pendingQueuedMessages.length > 0"
          class="pointer-events-none absolute inset-x-0 z-20"
          :class="subSessionTarget ? 'top-0' : 'top-11'"
        >
          <QueuedMessagesBubble
            :messages="pendingQueuedMessages"
            @steer="(id) => runtimeStore.promoteToSteer(id)"
            @remove="(id) => runtimeStore.removeQueuedMessage(id)"
          />
        </div>
      </Transition>
      <ScrollArea
        ref="timelineScrollAreaRef"
        class="min-h-0 flex-1 rounded-t-[0.6rem]"
      :viewport-class="rightSidebarOpen
        ? 'workspace-timeline-viewport pl-4 pr-10 sm:pl-5 sm:pr-11'
        : 'workspace-timeline-viewport px-4 sm:px-5'"
      :hide-scrollbar="true"
    >
      <div
        ref="workspaceContentColumnRef"
        class="mx-auto w-full max-w-[46.4rem]"
        :class="subSessionTarget ? 'pt-4 sm:pt-5' : 'pt-14 sm:pt-15'"
        data-testid="workspace-content-column"
      >
        <TransitionGroup name="turn-flow" tag="div" class="relative space-y-5" @after-leave="handleTurnFlowAfterLeave">
          <section
            v-if="isEmptyWorkspace"
            key="workspace-empty-state"
            class="flex min-h-[46vh] items-center justify-center px-5 py-10 text-center"
            data-testid="workspace-empty-state"
          >
            <h2 class="text-[28px] font-medium tracking-[-0.04em] text-stone-500">
              我能帮你做些什么？
            </h2>
          </section>
          <WorkspaceTurnItem
            v-for="turn in visibleTurns"
            :key="turn.turnId"
            :turn="turn"
            :events="turnEventsByTurnId.get(turn.turnId) ?? []"
            :should-show-agent-article="shouldShowAgentArticle(turn)"
            :rollback-in-flight="!!rollbackInFlight"
            :confirm-rollback="confirmRollback"
            :set-user-message-ref="(element) => setLatestUserMessageRef(element, turn.turnId)"
            :set-agent-message-ref="(element) => setLatestAgentMessageRef(element, turn.turnId)"
            :handle-markdown-render-complete="handleMarkdownRenderComplete"
            :should-use-markdown-assistant-rendering="shouldUseMarkdownAssistantRendering"
            :should-use-optimized-assistant-streaming="shouldUseOptimizedAssistantStreaming"
            :streaming-reasoning-stable="streamingReasoningStable"
            :streaming-reasoning-fade="streamingReasoningFade"
            :assistant-displayed-reasoning-fade-style="assistantDisplayedReasoningFadeStyle"
            :assistant-displayed-reasoning-fade-key="assistantDisplayedReasoningFadeKey"
          />
        </TransitionGroup>
        <!-- wave-14（用户裁定）：状态条位于消息流最下方（紧贴最后一条消息、随消息流滚动），
             不再固定在输入框上方；运行期间始终可见（含最终回答 streaming）。 -->
        <div
          v-if="shouldShowAgentRuntimeStatus && agentRuntimeStatus"
          class="runtime-status-row h-9 w-full min-w-0 overflow-hidden pt-2"
          data-testid="workspace-runtime-status-row"
        >
          <div
            class="runtime-status-slot h-7 w-full min-w-0 overflow-hidden"
            data-testid="workspace-runtime-status-slot"
            :data-visible="isRuntimeStatusVisible ? 'true' : 'false'"
            :aria-hidden="isRuntimeStatusVisible ? undefined : 'true'"
            style="pointer-events: none;"
          >
            <div
              class="runtime-status-slot-inner h-full w-full min-w-0"
              :class="{ 'runtime-status-slot-inner-hidden': !isRuntimeStatusVisible }"
            >
              <AgentRuntimeStatusBar
                :status="agentRuntimeStatus"
                :hide-process="hideProcess"
                :retry-hint="failedTurnRetry"
                @resume="handleResumeFailedTurn"
              />
            </div>
          </div>
        </div>
        <div
          :style="{ height: `${composerBufferHeightPx}px` }"
          data-testid="workspace-composer-buffer"
          aria-hidden="true"
        ></div>
        <div ref="scrollAnchorRef" aria-hidden="true" class="pointer-events-none" style="height:0;width:0"></div>
      </div>
      </ScrollArea>
    </div>

    <TurnDial
      :turns="visibleTurns"
      :active-turn-id="activeTurnIdForDial"
      :stick-to-sidebar="rightSidebarOpen"
      @select-turn="handleSelectDialTurn"
    />

    <WorkspaceComposer
      :read-only-sub-session="subSessionIsReadOnly"
      :show-reasoning-content="showReasoningContent"
      :hide-process="hideProcess"
      :can-undo-last-turn="canUndoLastTurn"
      :undo-shortcut-label="undoShortcutLabel"
      :handle-composer-keydown="handleComposerKeydown"
      :handle-primary-action="handlePrimaryAction"
      :handle-undo-last-turn="handleUndoLastTurn"
      :set-composer-shell-ref="setComposerShellRef"
      @update:show-reasoning-content="onShowReasoningContentChange"
      @update:hide-process="onHideProcessChange"
    >
      <template #top-right>
        <button
          v-show="showScrollToBottom"
          :class="[
            'absolute right-0 -top-11 z-20 flex items-center rounded-full border border-stone-200 bg-white/95 text-[12px] font-medium text-stone-600 backdrop-blur-sm transition-all duration-500 ease-out cursor-pointer shadow-[0_2px_8px_rgba(0,0,0,0.08)]',
            scrollToLatestHovered
              ? scrollToLatestHoverClass
              : 'w-[34px] h-[34px] p-0 justify-center gap-0'
          ]"
          data-testid="workspace-scroll-to-bottom"
          @click="handleScrollToBottom"
          @mouseenter="handleScrollToLatestMouseEnter"
          @mouseleave="handleScrollToLatestMouseLeave"
        >
          <ArrowDown class="h-3.5 w-3.5 shrink-0" />
          <span
            :class="[
              'overflow-hidden whitespace-nowrap transition-all duration-500 ease-out',
              scrollToLatestHovered ? 'max-w-[5em] opacity-100' : 'max-w-0 opacity-0'
            ]"
          >滚动到最新</span>
          <span
            v-if="unreadCount > 0"
            :class="[
              'overflow-hidden whitespace-nowrap transition-all duration-500 ease-out',
              scrollToLatestHovered ? 'max-w-[3.5em] opacity-100' : 'max-w-0 opacity-0'
            ]"
          ><span class="flex h-5 min-w-5 items-center justify-center rounded-full bg-stone-800 px-1.5 text-[10px] font-semibold text-white">{{ unreadCount > 99 ? '99+' : unreadCount }}</span></span>
        </button>
      </template>
      <template #footer>
        <ComposerTelemetryBar
          :context-display-tokens="composerContextDisplayTokens"
          :context-window-tokens="composerContextWindowTokens"
          :cache-hit-ratio="composerCacheHitRatio"
          :ttft-ms="composerTokenSpeedDebugInfo?.ttftMs ?? null"
          :token-generation-speed="composerTokenGenerationSpeed"
        />
      </template>
    </WorkspaceComposer>

    <ShortcutsHelpModal v-model:open="showShortcutsModal" />
  </section>
</template>

<style scoped>
/* 每个 turn 独立渲染隔离，防止工具状态变化/思考流式时整列重排 */
:deep([data-testid="workspace-content-column"] > div > section[data-turn-id]) {
  content-visibility: auto;
  contain-intrinsic-size: auto 3rem;
}

/* 内容列创建布局隔离边界，减少流式输出时的连锁重排 */
[data-testid="workspace-content-column"] {
  contain: layout style paint;
  overflow-anchor: none;
}

:deep(.workspace-timeline-viewport) {
  overflow-anchor: none;
}

:deep(.turn-flow-enter-active),
:deep(.turn-flow-leave-active) {
  transition:
    opacity 320ms cubic-bezier(0.25, 0.46, 0.45, 0.94),
    transform 320ms cubic-bezier(0.25, 0.46, 0.45, 0.94);
}

:deep(.turn-flow-leave-active) {
  position: absolute;
  left: 0;
  right: 0;
}

:deep(.turn-flow-enter-from) {
  opacity: 0;
  transform: translateY(0.55rem);
}

:deep(.turn-flow-leave-to) {
  opacity: 0;
  transform: translateY(-0.35rem);
}

:deep(.turn-flow-move) {
  transition: transform 360ms cubic-bezier(0.25, 0.46, 0.45, 0.94);
}

@media (prefers-reduced-motion: reduce) {
  :deep(.turn-flow-enter-active),
  :deep(.turn-flow-leave-active),
  :deep(.turn-flow-move) {
    transition: none !important;
  }

  :deep(.turn-flow-enter-from),
  :deep(.turn-flow-leave-to) {
    opacity: 1;
    transform: none;
  }

  .runtime-status-slot,
  .runtime-status-slot-inner,
  .queue-dock-fade-enter-active,
  .queue-dock-fade-leave-active {
    transition: none !important;
  }

  .queue-dock-fade-enter-from,
  .queue-dock-fade-leave-to {
    opacity: 1;
    transform: none;
  }
}

:global([data-pds-reduce-motion="true"]) .queue-dock-fade-enter-active,
:global([data-pds-reduce-motion="true"]) .queue-dock-fade-leave-active {
  transition: none !important;
}

:global([data-pds-reduce-motion="true"]) .queue-dock-fade-enter-from,
:global([data-pds-reduce-motion="true"]) .queue-dock-fade-leave-to {
  opacity: 1;
  transform: none;
}

.queue-dock-fade-enter-active,
.queue-dock-fade-leave-active {
  transition:
    opacity 180ms cubic-bezier(0.23, 1, 0.32, 1),
    transform 180ms cubic-bezier(0.23, 1, 0.32, 1);
}

.queue-dock-fade-enter-from,
.queue-dock-fade-leave-to {
  opacity: 0;
  transform: translateY(-6px);
}

.rollback-progress-overlay {
  position: fixed;
  z-index: 40;
  pointer-events: none;
  transform: translate(-50%, -50%);
}

.rollback-progress-card {
  display: inline-flex;
  align-items: center;
  gap: 0.6rem;
  border-radius: 12px;
  background: rgba(255, 255, 255, 0.94);
  color: rgba(87, 83, 78, 0.85);
  padding: 0.75rem 1.2rem;
  font-size: 14px;
  font-weight: 500;
  line-height: 1;
  backdrop-filter: blur(14px);
}

.rollback-progress-icon {
  width: 0.9rem;
  height: 0.9rem;
  color: rgba(87, 83, 78, 0.56);
  animation: rollback-progress-spin 0.9s linear infinite;
}

@keyframes rollback-progress-spin {
  from {
    transform: rotate(0deg);
  }

  to {
    transform: rotate(-360deg);
  }
}

/* 底部状态行仅做布局/样式隔离，避免无效的 transform 过渡与合成层提升 */
.runtime-status-row {
  contain: layout style;
}

.runtime-status-slot {
  transition:
    opacity 200ms cubic-bezier(0.23, 1, 0.32, 1),
    visibility 0s linear 200ms;
}

.runtime-status-slot[data-visible="true"] {
  opacity: 1;
  visibility: visible;
  transition:
    opacity 200ms cubic-bezier(0.23, 1, 0.32, 1),
    visibility 0s linear 0s;
}

.runtime-status-slot[data-visible="false"] {
  opacity: 0;
  visibility: hidden;
}

.runtime-status-slot-inner {
  transform: translateY(0);
  transition: transform 200ms cubic-bezier(0.23, 1, 0.32, 1);
}

.runtime-status-slot-inner-hidden {
  transform: translateY(2px);
}

/* wave-11.2 F6：隐藏态暂停 Braille 动效，避免不可见时仍持续消耗合成/重绘。 */
.runtime-status-slot[data-visible="false"] :deep(.runtime-status-braille),
.runtime-status-slot[data-visible="false"] :deep(.runtime-status-braille *) {
  animation-play-state: paused;
}
</style>

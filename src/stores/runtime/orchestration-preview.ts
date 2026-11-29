// 浏览器预览兜底流与提交看门狗超时子域（由 orchestration.ts 拆分，语义零改动）
import { isTauriAvailable, safeInvoke } from "@/lib/tauri";
import { useProviderStore } from "@/stores/providers";
import { debugLog, wait } from "@/lib/runtime/utils";
import type { TraceTimelineEntry } from "@/types/runtime";
import {
  BROWSER_PREVIEW_CHUNKS,
  BROWSER_PREVIEW_FALLBACK_REASON,
  BROWSER_PREVIEW_MODEL_NAME,
  BROWSER_PREVIEW_PROVIDER_NAME,
  BROWSER_PREVIEW_SESSION_SUMMARY,
  BROWSER_PREVIEW_TRACE_TITLE,
} from "@/lib/runtime/constants";
import {
  applyProviderPatchToTraceTimeline,
  buildAssistantModelLabel,
  cloneTraceTimeline,
  createBrowserPreviewTraceSteps,
  createBrowserPreviewTraceTimeline,
  createSubmitFailureTraceSteps,
  createSubmitFailureTraceTimeline,
  finalizeCancelledTraceSteps,
} from "@/lib/runtime/trace";
import {
  buildTurnTitle,
} from "@/lib/runtime/messages";
import { createBrowserPreviewTerminalEnvelope } from "@/lib/runtime/phases";
import { SUBMISSION_WATCHDOG_TIMEOUT_MS } from "./turn-execution";
import type { RuntimeStoreThis } from "./types";

export function createOrchestrationPreviewActions() {
  return {
  async runBrowserPreviewTurn(this: RuntimeStoreThis, requestId: string) {
    const providerStore = useProviderStore();
    const provider = providerStore.currentProvider;
    const model = providerStore.currentModel;
    this.browserPreviewRunToken += 1;
    const runToken = this.browserPreviewRunToken;
    const previewProviderName = provider?.name ?? BROWSER_PREVIEW_PROVIDER_NAME;
    const previewModelName = model?.model ?? model?.name ?? BROWSER_PREVIEW_MODEL_NAME;
    const assistantModelLabel = buildAssistantModelLabel(previewProviderName, previewModelName);

    this.providerRequestedName = previewProviderName;
    debugLog("browser-preview:start", {
      turnId: requestId
    });
    this.providerName = previewProviderName;
    this.providerProtocol = provider?.protocol ?? "openai-completions";
    this.providerModel = previewModelName;
    this.providerSource = "browser_preview";
    this.providerMode = "browser_preview";
    this.inputTokens = null;
    this.outputTokens = null;
    this.totalTokens = null;
    this.firstTokenLatencyMs = null;
    // wave-metrics（task-4）：新轮起点清空上一轮结算快照（与 firstTokenLatencyMs 同一清理点），
    // 待本轮事件携带 metrics 再落库；无快照期间消费侧回退既有 trace 反推路径（I7）。
    this.liveMetrics = null;
    this.activeProviderCallRecords = [];
    this.fallbackReason = BROWSER_PREVIEW_FALLBACK_REASON;

    await wait(120);
    if (runToken !== this.browserPreviewRunToken || this.activeTurnId !== requestId) {
      return;
    }
    const assistantMessage = this.ensureAssistantMessage(requestId, assistantModelLabel);
    assistantMessage.content = "";

    for (const chunk of BROWSER_PREVIEW_CHUNKS) {
      await wait(80);
      if (runToken !== this.browserPreviewRunToken || this.activeTurnId !== requestId) {
        return;
      }
      assistantMessage.content += chunk;
      this.scheduleDeferredPersist();
    }

    assistantMessage.status = "done";
    assistantMessage.modelName = assistantModelLabel;
    assistantMessage.tokenCount = null;

    this.phase = "completed";
    this.sessionSummary = BROWSER_PREVIEW_SESSION_SUMMARY;
    this.traceSteps = createBrowserPreviewTraceSteps();
    this.publishTraceTimeline(createBrowserPreviewTraceTimeline());
    this.toolActivities = [];
    const terminalSequence = this.traceTimeline[this.traceTimeline.length - 1]?.sequence ?? this.traceSteps.length;
    const terminalEnvelope = createBrowserPreviewTerminalEnvelope(
      requestId,
      "turn.completed",
      terminalSequence,
      Date.now()
    );
    this.commitTurnEventCursor({
      turnId: requestId,
      eventId: terminalEnvelope.eventId,
      sequence: terminalEnvelope.sequence,
      emittedAtMs: terminalEnvelope.emittedAtMs
    });
    this.commitTurnTraceTimeline(requestId, this.traceTimeline, {
      eventId: terminalEnvelope.eventId,
      eventType: terminalEnvelope.eventType,
      eventVersion: terminalEnvelope.eventVersion,
      sequence: terminalEnvelope.sequence,
      emittedAtMs: terminalEnvelope.emittedAtMs,
      phase: "completed",
      traceSteps: this.traceSteps,
      toolActivities: [],
      sessionSummary: this.sessionSummary,
      fallbackReason: this.fallbackReason,
      title:
        this.messages.find((item) => item.turnId === requestId && item.role === "user")?.content
          ? buildTurnTitle(this.messages.find((item) => item.turnId === requestId && item.role === "user")?.content ?? "")
          : BROWSER_PREVIEW_TRACE_TITLE,
      error: null
    });
    this.persistHistory();
    void this.loadSessionCatalog();
    debugLog("browser-preview:completed", {
      turnId: requestId
    });
    this.clearSubmissionWatchdog();
    this.isSubmitting = false;
    this.activeTurnId = null;
    this.activeRunId = null;
  },
  cancelBrowserPreviewTurn(this: RuntimeStoreThis, turnId: string) {
    if (this.activeTurnId !== turnId) {
      return false;
    }

    this.browserPreviewRunToken += 1;
    const cancelledTraceSteps = finalizeCancelledTraceSteps(this.traceSteps);
    const assistantMessage = this.ensureAssistantMessage(
      turnId,
      buildAssistantModelLabel(this.providerName, this.providerModel)
    );
    // wave-64 §2 F2：取消**不得**另起消息 —— 禁止向助手消息正文写占位（如「本轮已停止。」）。
    // 终态由唯一的状态消息（`agentRuntimeStatus.mode === "stopped"`）承载，正文保持已产出内容。
    assistantMessage.reasoningContent = null;
    assistantMessage.status = "done";

    const traceTimeline: TraceTimelineEntry[] = createBrowserPreviewTraceTimeline().map((entry) =>
      entry.kind === "call_model"
        ? {
            ...entry,
            state: "cancelled" as const,
            text: assistantMessage.content,
            fallbackReason: this.fallbackReason
          }
        : entry
    );

    this.phase = "cancelled";
    this.error = null;
    this.traceSteps = cancelledTraceSteps;
    this.publishTraceTimeline(traceTimeline);
    this.toolActivities = [];
    const terminalSequence = traceTimeline[traceTimeline.length - 1]?.sequence ?? cancelledTraceSteps.length;
    const terminalEnvelope = createBrowserPreviewTerminalEnvelope(
      turnId,
      "turn.cancelled",
      terminalSequence,
      Date.now()
    );
    this.commitTurnEventCursor({
      turnId,
      eventId: terminalEnvelope.eventId,
      sequence: terminalEnvelope.sequence,
      emittedAtMs: terminalEnvelope.emittedAtMs
    });
    this.commitTurnTraceTimeline(turnId, traceTimeline, {
      eventId: terminalEnvelope.eventId,
      eventType: terminalEnvelope.eventType,
      eventVersion: terminalEnvelope.eventVersion,
      sequence: terminalEnvelope.sequence,
      emittedAtMs: terminalEnvelope.emittedAtMs,
      phase: "cancelled",
      traceSteps: cancelledTraceSteps,
      toolActivities: [],
      sessionSummary: this.sessionSummary,
      fallbackReason: this.fallbackReason,
      title:
        this.messages.find((item) => item.turnId === turnId && item.role === "user")?.content
          ? buildTurnTitle(this.messages.find((item) => item.turnId === turnId && item.role === "user")?.content ?? "")
          : BROWSER_PREVIEW_TRACE_TITLE,
      error: "stopped_by_user"
    });
    this.persistHistory();
    void this.loadSessionCatalog();
    this.clearSubmissionWatchdog();
    this.isSubmitting = false;
    this.activeTurnId = null;
    this.activeRunId = null;
    debugLog("browser-preview:cancelled", {
      turnId
    });
    return true;
  },
  handleSubmissionWatchdogTimeout(this: RuntimeStoreThis, turnId: string) {
    this.submissionWatchdogTimerId = null;
    if (!this.isSubmitting || this.activeTurnId !== turnId) {
      return;
    }
    debugLog("watchdog:submission-timeout", {
      turnId,
      timeoutMs: SUBMISSION_WATCHDOG_TIMEOUT_MS
    });
    // 兜底（RC3）：优先收敛同一 turn 下已存在的 assistant 消息（兼容既有消息 id
    // 命名，如 `${turnId}-assistant`）；不存在时用 ensureAssistantMessage 创建兜底消息
    // （后端从未 emit turn:started 的场景），再统一收敛为 error + 兜底文本，使其通过
    // buildTurnHistory 过滤（status!=='pending' && content 非空）进入历史与模型上下文。
    const assistantMessage =
      this.messages.find((message) => message.turnId === turnId && message.role === "assistant") ??
      this.ensureAssistantMessage(
        turnId,
        buildAssistantModelLabel(this.providerName, this.providerModel)
      );
    assistantMessage.status = "error";
    assistantMessage.errorDetail = "submission_watchdog_timeout";
    // 保持消息流纯净：严禁向助手消息内容注入工程内部看门狗文案，保持已接收流式片段或留空
    if (!assistantMessage.content) {
      assistantMessage.content = "";
    }
    this.messageRevision = null;

    // Trace 终态收敛：收敛 traceSteps 与 traceTimeline，将进行态标记为 error
    this.traceSteps = createSubmitFailureTraceSteps();
    const baseFailureTimeline = this.traceTimeline && this.traceTimeline.length > 0
      ? cloneTraceTimeline(this.traceTimeline)
      : createSubmitFailureTraceTimeline();

    let updatedCallModel = false;
    for (let i = baseFailureTimeline.length - 1; i >= 0; i--) {
      const entry = baseFailureTimeline[i];
      if (entry && (entry.kind === "call_model" || entry.kind === "call_tool")) {
        if (entry.state === "active" || entry.state === "pending") {
          entry.state = "error";
          entry.error = "submission_watchdog_timeout";
          updatedCallModel = true;
        }
      }
    }
    if (!updatedCallModel && baseFailureTimeline.length > 0) {
      const lastEntry = baseFailureTimeline[baseFailureTimeline.length - 1];
      if (lastEntry) {
        lastEntry.state = "error";
        lastEntry.error = "submission_watchdog_timeout";
      }
    }

    const failurePatch = {
      providerName: this.providerName || null,
      providerProtocol: this.providerProtocol || null,
      providerModel: this.providerModel || null
    };
    const patchedTimeline = applyProviderPatchToTraceTimeline(baseFailureTimeline, failurePatch);
    this.publishTraceTimeline(patchedTimeline);
    this.commitTurnTraceTimeline(turnId, this.traceTimeline, {
      phase: "failed",
      traceSteps: this.traceSteps,
      toolActivities: this.toolActivities,
      providerRequestedName: this.providerRequestedName,
      providerName: this.providerName,
      providerProtocol: this.providerProtocol,
      providerModel: this.providerModel,
      error: "submission_watchdog_timeout"
    });

    // 尝试向后端发出取消/停止指令，避免后端孤儿任务持续占用。
    // 先做调用时点快照，避免下方状态复位后取到 null。
    const activeRunIdToStop = this.activeRunId;
    const watchdogSessionId = this.sessionId ?? null;
    const watchdogRunId = this.activeRunId ?? null;
    if (isTauriAvailable()) {
      try {
        // RC2：fire-and-forget 调用后端 fail_turn_for_watchdog 命令，使后端持久化 failed
        // trace（后端权威 trace 落盘）。后端不可用/失败不得影响前端解锁；保留既有
        // stop_graph_run/stop_turn 调用不变（契约边界：不停用旧命令）。
        const failRes = safeInvoke("fail_turn_for_watchdog", {
          turnId,
          sessionId: watchdogSessionId,
          runId: watchdogRunId,
          error: "submission_watchdog_timeout"
        });
        if (failRes && typeof (failRes as Promise<unknown>).catch === "function") {
          void (failRes as Promise<unknown>).catch(() => {});
        }

        if (activeRunIdToStop) {
          const res = safeInvoke("stop_graph_run", { runId: activeRunIdToStop });
          if (res && typeof (res as Promise<unknown>).catch === "function") {
            void (res as Promise<unknown>).catch(() => {});
          }
        } else {
          const res = safeInvoke("stop_turn", { turnId });
          if (res && typeof (res as Promise<unknown>).catch === "function") {
            void (res as Promise<unknown>).catch(() => {});
          }
        }
      } catch {
        // ignore
      }
    }

    this.isSubmitting = false;
    this.activeTurnId = null;
    this.activeRunId = null;
    this.phase = "failed";
    this.error = "响应超时，已停止等待";
    this.persistHistory();
  },
  };
}

// 历史分支回滚/检出/持久化子域（由 orchestration.ts 拆分，语义零改动）
import { isTauriAvailable, safeInvoke } from "@/lib/tauri";
import { debugLog } from "@/lib/runtime/utils";
import { CACHED_STATE_VERSION } from "@/lib/runtime/constants";
import type {
  ChatMessage,
  HistoryCheckoutMode,
  HistoryCheckoutResult,
  RuntimePhase,
} from "@/types/runtime";
import type { PersistedRuntimeState } from "@/lib/runtime/types";
import type { HistoryCheckoutWireResult } from "@/lib/runtime/history";
import {
  cloneHistoryBranches,
  cloneHistoryNodes,
  cloneHistoryStateAuditSummary,
  normalizeHistoryCheckoutResult,
  normalizeHistoryRestoreResult,
  previewHistoryMutationUnavailable,
} from "@/lib/runtime/history";
import { previewMessageStateDeltaMessages } from "@/lib/runtime/messages";
import { isTerminalPhase } from "@/lib/runtime/phases";
import {
  cloneTraceTimeline,
  createDefaultTraceSteps,
  createDefaultTraceTimeline,
  normalizeReasoningContent,
} from "@/lib/runtime/trace";
import {
  buildEventCursorByTurnTraceHistory,
  deriveRetrievedContextFromSnapshot,
  hasPersistableMessages,
  loadPersistedRuntimeState,
  persistSessionState,
  persistSessionStateAndRuntimeMaps,
  removePersistedSessionState,
} from "@/lib/runtime/sessions";
import type { RuntimeStoreThis } from "./types";

export function createOrchestrationHistoryActions() {
  return {
  rollbackToInitialState(this: RuntimeStoreThis) {
    this.cancelDeferredPersist();
    this.cancelStreamFlush();
    this.phase = "idle";
    this.error = null;
    this.draftMessage = "";
    this.sessionSummary = "";
    this.retrievedContext = deriveRetrievedContextFromSnapshot({
      conversationId: this.sessionId,
      title: "新对话",
      summary: "",
      history: [],
      attachmentAssets: [],
      turnTraceHistory: [],
      historyStateEvidence: [],
      historyStateAuditSummary: null,
      runControlAuditSummary: null,
      turnCount: 0,
      lastReferencedFile: null,
      updatedAtMs: Date.now()
    });
    this.providerRequestedName = "";
    this.providerName = "";
    this.providerProtocol = "";
    this.providerModel = "";
    this.providerSource = "";
    this.providerMode = "";
    this.fallbackReason = null;
    this.inputTokens = null;
    this.outputTokens = null;
    this.totalTokens = null;
    this.firstTokenLatencyMs = null;
    // wave-metrics（task-4）：新轮起点清空上一轮结算快照（与 firstTokenLatencyMs 同一清理点），
    // 待本轮事件携带 metrics 再落库；无快照期间消费侧回退既有 trace 反推路径（I7）。
    this.liveMetrics = null;
    this.activeProviderCallRecords = [];
    this.clearSubmissionWatchdog();
    this.isSubmitting = false;
    this.activeTurnId = null;
    this.activeRunId = null;
    this.latestExecutionCheckpoint = null;
    this.latestGraphRunSubmissionPlan = null;
    this.latestGraphRunControlBoundaryEvidence = [];
    this.latestRunControlAuditSummary = null;
    this.latestHistoryStateAuditSummary = null;
    this.visibleNodeId = null;
    this.cursorVersion = null;
    this.messageRevision = null;
    this.historyCursorMode = "live";
    this.messages = [];
    this.activeBranchId = null;
    this.branchHeadNodeId = null;
    this.historyNodes = [];
    this.historyBranches = [];
    this.attachmentAssets = [];
    this.toolActivities = [];
    this.traceSteps = createDefaultTraceSteps();
    this.publishTraceTimeline(createDefaultTraceTimeline());
    this.turnTraceHistory = [];
    this.eventCursorByTurnId = {};
    this.streamBufferTurnId = null;
    this.streamFlushTimerId = null;
    this.streamBufferText = "";
    this.streamBufferReasoning = "";
    this.initialRollbackActive = true;
    this.persistHistory();
  },
  rollbackToTurnBoundary(this: RuntimeStoreThis, turnId: string) {
    const targetTurnId = turnId.trim();
    if (!targetTurnId) {
      return false;
    }

    let truncationIndex = -1;
    for (let i = this.messages.length - 1; i >= 0; i--) {
      if (this.messages[i]?.turnId === targetTurnId) {
        truncationIndex = i;
        break;
      }
    }
    if (truncationIndex < 0) {
      return false;
    }

    this.cancelDeferredPersist();
    this.cancelStreamFlush();
    this.messages = this.messages.slice(0, truncationIndex + 1);
    const retainedTurnIds = new Set(this.messages.map((message) => message.turnId));
    this.turnTraceHistory = this.turnTraceHistory.filter((trace) => retainedTurnIds.has(trace.turnId));
    this.eventCursorByTurnId = buildEventCursorByTurnTraceHistory(this.turnTraceHistory);
    this.traceSteps = createDefaultTraceSteps();
    const lastTrace = this.turnTraceHistory[this.turnTraceHistory.length - 1];
    this.publishTraceTimeline(
      lastTrace?.traceTimeline?.length
        ? cloneTraceTimeline(lastTrace.traceTimeline)
        : createDefaultTraceTimeline()
    );
    this.toolActivities = [];
    this.error = null;
    this.clearSubmissionWatchdog();
    this.isSubmitting = false;
    this.activeTurnId = null;
    this.activeRunId = null;
    this.latestExecutionCheckpoint = null;
    this.latestGraphRunSubmissionPlan = null;
    this.latestGraphRunControlBoundaryEvidence = [];
    this.latestRunControlAuditSummary = null;
    this.latestHistoryStateAuditSummary = null;
    this.messageRevision = null;
    this.initialRollbackActive = false;
    this.phase = this.messages.length > 0 ? "ready" : "idle";
    this.persistHistory();
    return true;
  },
  async checkoutHistoryNode(this: RuntimeStoreThis, nodeId: string, mode: HistoryCheckoutMode = "transcript_only", turnId?: string | null) {
    const sessionId = this.sessionId;
    if (!sessionId || !nodeId.trim()) {
      return null;
    }

    let result: HistoryCheckoutResult;
    if (isTauriAvailable()) {
      let payload: HistoryCheckoutWireResult;
      try {
        payload = await safeInvoke<HistoryCheckoutWireResult>("checkout_history_node", {
          sessionId,
          nodeId,
          mode,
          expectedCursorVersion: this.cursorVersion
        });
      } catch (error) {
        this.sessionError = `历史 checkout 冲突或失败：${String(error)}`;
        return null;
      }

      const messageCountBefore = this.messages.length;
      const targetNode = this.historyNodes.find((item) => item.nodeId === nodeId) ?? null;
      const targetIsInitialState = targetNode ? !targetNode.turnId?.trim() : false;
      const previewMessages = previewMessageStateDeltaMessages(
        this.messages,
        payload.messageDelta ?? null,
        this.sessionId,
        this.messageRevision
      );
      const shouldSkipBlankIntermediateDelta =
        !targetIsInitialState &&
        messageCountBefore > 0 &&
        previewMessages !== null &&
        previewMessages.length === 0;
      const deltaApplied = shouldSkipBlankIntermediateDelta
        ? false
        : this.applyMessageStateDelta(payload.messageDelta ?? null);

      if (!deltaApplied) {
        const preservedDraft = this.draftMessage;
        await this.loadSessionState(sessionId, {
          refreshCatalog: false,
          nodeId
        });
        this.draftMessage = preservedDraft;
      }

      // Safety net: when a non-initial checkout unexpectedly empties the
      // transcript, force one more host round-trip. An initial/root checkout
      // is expected to clear messages, so reloading there only causes a
      // visible empty-then-rehydrate jump.
      if (this.messages.length === 0 && messageCountBefore > 0 && !targetIsInitialState) {
        debugLog("checkout:safety-reload", {
          sessionId,
          nodeId,
          messageCountBefore,
          deltaApplied
        });
        const preservedDraft = this.draftMessage;
        await this.loadSessionState(sessionId, {
          refreshCatalog: false,
          nodeId: null
        });
        this.draftMessage = preservedDraft;
      }

      this.historyCursorMode = "live";
      this.initialRollbackActive = false;

      result = normalizeHistoryCheckoutResult(payload, this.historyNodes, this.historyBranches);
    } else {
      const targetTurnId = this.findCheckpointTurnIdByNodeId(nodeId);
      const resolvedTurnId = targetTurnId?.trim() || turnId?.trim() || null;
      let truncationIndex = -1;
      const targetNode = this.historyNodes.find((item) => item.nodeId === nodeId) ?? null;
      const targetIsInitialState = !targetNode?.turnId?.trim();
      if (resolvedTurnId) {
        for (let i = this.messages.length - 1; i >= 0; i--) {
          if ((this.messages[i] as ChatMessage).turnId === resolvedTurnId) {
            truncationIndex = i;
            break;
          }
        }
      }
      if (targetIsInitialState) {
        this.rollbackToInitialState();
        this.initialRollbackActive = false;
      } else if (truncationIndex >= 0) {
        this.messages = this.messages.slice(0, truncationIndex + 1);
        this.turnTraceHistory = this.turnTraceHistory.filter(
          (trace) => this.messages.some((msg) => msg.turnId === trace.turnId)
        );
        this.eventCursorByTurnId = buildEventCursorByTurnTraceHistory(this.turnTraceHistory);
        this.traceSteps = createDefaultTraceSteps();
        const lastTrace = this.turnTraceHistory[this.turnTraceHistory.length - 1];
        this.publishTraceTimeline(
          lastTrace?.traceTimeline?.length
            ? cloneTraceTimeline(lastTrace.traceTimeline)
            : createDefaultTraceTimeline()
        );
        // 1-branch 模式：撤回后 checkout 的 checkpoint 成为新的当前状态
        this.branchHeadNodeId = nodeId;
        this.historyCursorMode = "live";
        this.initialRollbackActive = false;
        // 撤回完成后过滤 historyNodes：只保留目标节点及其祖先节点
        const ancestorIds = new Set<string>();
        const collectAncestors = (startId: string) => {
          let currentId: string | null = startId;
          while (currentId && !ancestorIds.has(currentId)) {
            ancestorIds.add(currentId);
            const node = this.historyNodes.find((n) => n.nodeId === currentId);
            currentId = node?.parentNodeId?.trim() || null;
          }
        };
        collectAncestors(nodeId);
        this.historyNodes = this.historyNodes.filter((n) => ancestorIds.has(n.nodeId));
      }

      result = {
        sessionId,
        nodeId,
        visibleNodeId: nodeId,
        activeBranchId: this.activeBranchId,
        branchHeadNodeId: nodeId,
        workspaceNodeId: this.visibleNodeId,
        mode: "live",
        requestedMode: mode,
        appliedMode: "transcript_only",
        transcriptRestoreApplied: true,
        workspaceRollbackCapable: false,
        workspaceRestoreCapable: false,
        workspaceRollbackApplied: false,
        degraded: mode === "transcript_and_workspace",
        degradedToTranscriptOnly: mode === "transcript_and_workspace",
        degradationReason:
          mode === "transcript_and_workspace" ? "workspace_rollback_unsupported" : null,
        historyStateEvidence: null,
        historyStateAuditSummary: null,
        historyNodes: this.historyNodes,
        historyBranches: this.historyBranches
      };
    }

    this.applyHistoryState(sessionId, result);
    this.latestHistoryStateAuditSummary = cloneHistoryStateAuditSummary(
      result.historyStateAuditSummary ?? null
    );
    // checkout 完成后持久化完整状态，确保崩溃恢复时仍处于撤回后的视图
    this.persistHistory();
    return result;
  },
  async restoreBranchHead(this: RuntimeStoreThis, branchId?: string | null) {
    const targetBranchId = branchId?.trim() || this.activeBranchId;
    if (!this.sessionId || !targetBranchId) {
      return null;
    }

    if (!isTauriAvailable()) {
      this.sessionError = previewHistoryMutationUnavailable();
      return null;
    }

    const result = await this.performHistoryOperation({
      cmd: "restore_branch_head",
      invokeArgs: { branchId: targetBranchId },
      normalize: (payload) => normalizeHistoryRestoreResult(payload, this.historyNodes, this.historyBranches),
      selectNodeId: (payload) => payload.restoredNodeId ?? payload.cursor?.visibleNodeId ?? null,
      errorMessagePrefix: "恢复 branch head"
    });
    if (result) {
      this.historyCursorMode = "live";
      this.clearSubmissionWatchdog();
      this.activeTurnId = null;
      this.activeRunId = null;
      this.isSubmitting = false;
      this.latestExecutionCheckpoint = null;
    }
    return result;
  },
  persistHistory(this: RuntimeStoreThis) {
    this.cancelDeferredPersist();
    if (!hasPersistableMessages(this.messages) && !this.initialRollbackActive) {
      removePersistedSessionState(this.sessionId);
      debugLog("persist:skip-empty", {
        sessionId: this.sessionId
      });
      return;
    }

    const payload: PersistedRuntimeState = {
      cachedStateVersion: CACHED_STATE_VERSION,
      phase: this.phase,
      canonicalTerminalPhase: !this.initialRollbackActive && isTerminalPhase(this.phase)
        ? this.phase
        : undefined,
      messages: this.messages,
      attachmentAssets: this.attachmentAssets,
      // turnTraceHistory intentionally excluded — trace data lives on the backend
      sessionSummary: this.sessionSummary,
      providerRequestedName: this.providerRequestedName,
      providerName: this.providerName,
      providerProtocol: this.providerProtocol,
      providerModel: this.providerModel,
      providerSource: this.providerSource,
      providerMode: this.providerMode,
      fallbackReason: this.fallbackReason,
      inputTokens: this.inputTokens,
      outputTokens: this.outputTokens,
      totalTokens: this.totalTokens,
      firstTokenLatencyMs: this.firstTokenLatencyMs,
      visibleNodeId: this.visibleNodeId,
      branchHeadNodeId: this.branchHeadNodeId,
      activeBranchId: this.activeBranchId,
      historyCursorMode: this.historyCursorMode,
      historyNodes: cloneHistoryNodes(this.historyNodes),
      historyBranches: cloneHistoryBranches(this.historyBranches),
      cursorVersion: this.cursorVersion,
      initialRollbackActive: this.initialRollbackActive,
      checkpoint: this.latestExecutionCheckpoint ? { ...this.latestExecutionCheckpoint } : null,
      runningTurnId: this.activeTurnId,
      // PA-081：会话归属随持久化往返（浏览器恢复保持分组稳定）。
      sessionWorkspaceId: this.sessionWorkspaceId
    };

    try {
      persistSessionStateAndRuntimeMaps(
        this.sessionId,
        payload,
        this.runningSessionMap,
        this.completedSessionSet,
        this.failedSessionSet
      );
      debugLog("persist", {
        sessionId: this.sessionId,
        messages: this.messages.length,
        traces: this.turnTraceHistory.length,
        phase: this.phase,
        hasCheckpoint: !!this.latestExecutionCheckpoint,
        hasRunningTurn: !!this.activeTurnId,
        runningSessionCount: Object.keys(this.runningSessionMap).length
      });
    } catch {
      // Ignore storage failures and keep runtime in memory.
      debugLog("persist:error");
    }
  },
  updatePersistedBackgroundSession(this: RuntimeStoreThis, 
    sessionId: string,
    turnId: string,
    patch: {
      content?: string | null;
      reasoningContent?: string | null;
      status: ChatMessage["status"];
      modelName?: string | null;
      tokenCount?: number | null;
      phase: RuntimePhase;
      sessionSummary?: string | null;
      providerRequestedName?: string | null;
      providerName?: string | null;
      providerProtocol?: string | null;
      providerModel?: string | null;
      providerSource?: string | null;
      providerMode?: string | null;
      fallbackReason?: string | null;
      inputTokens?: number | null;
      outputTokens?: number | null;
      totalTokens?: number | null;
      firstTokenLatencyMs?: number | null;
      errorDetail?: string | null;
    }
  ) {
    const persisted = loadPersistedRuntimeState(sessionId);
    if (!persisted) {
      return;
    }

    const messages = persisted.messages.map((message) => ({
      ...message,
      attachments: message.attachments?.map((attachment) => ({ ...attachment })) ?? []
    }));
    let assistantMessage = messages.find(
      (message) => message.turnId === turnId && message.role === "assistant"
    );

    if (!assistantMessage) {
      assistantMessage = {
        id: `assistant-${turnId}`,
        turnId,
        role: "assistant",
        content: "",
        attachments: [],
        reasoningContent: null,
        status: patch.status,
        tokenCount: null,
        modelName: patch.modelName?.trim() || undefined
      };
      messages.push(assistantMessage);
    }

    const nextContent = patch.content?.trim();
    if (nextContent) {
      assistantMessage.content = patch.content ?? assistantMessage.content;
    }
    assistantMessage.reasoningContent = normalizeReasoningContent(
      patch.reasoningContent ?? assistantMessage.reasoningContent ?? null
    );
    assistantMessage.status = patch.status;
    assistantMessage.modelName = patch.modelName?.trim() || assistantMessage.modelName;
    assistantMessage.tokenCount = patch.tokenCount ?? assistantMessage.tokenCount ?? null;
    assistantMessage.errorDetail = patch.errorDetail ?? assistantMessage.errorDetail ?? null;

    persistSessionState(sessionId, {
      ...persisted,
      phase: patch.phase,
      canonicalTerminalPhase: isTerminalPhase(patch.phase)
        ? patch.phase
        : persisted.canonicalTerminalPhase,
      messages,
      sessionSummary: patch.sessionSummary ?? persisted.sessionSummary,
      providerRequestedName: patch.providerRequestedName ?? persisted.providerRequestedName,
      providerName: patch.providerName ?? persisted.providerName,
      providerProtocol: patch.providerProtocol ?? persisted.providerProtocol,
      providerModel: patch.providerModel ?? persisted.providerModel,
      providerSource: patch.providerSource ?? persisted.providerSource,
      providerMode: patch.providerMode ?? persisted.providerMode,
      fallbackReason:
        patch.fallbackReason === undefined ? persisted.fallbackReason : patch.fallbackReason,
      inputTokens: patch.inputTokens ?? persisted.inputTokens,
      outputTokens: patch.outputTokens ?? persisted.outputTokens,
      totalTokens: patch.totalTokens ?? persisted.totalTokens,
      firstTokenLatencyMs: patch.firstTokenLatencyMs ?? persisted.firstTokenLatencyMs
    });
  },
  };
}

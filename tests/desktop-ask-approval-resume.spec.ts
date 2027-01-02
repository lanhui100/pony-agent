import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushPromises, mount } from "@vue/test-utils";
import { createPinia, setActivePinia } from "pinia";

type TauriEventHandler = (event: { payload: unknown }) => void;

const listeners = new Map<string, TauriEventHandler[]>();

const mockSafeInvoke = vi.fn();
const mockSafeListen = vi.fn(
  async (eventName: string, handler: TauriEventHandler) => {
    const existing = listeners.get(eventName) ?? [];
    existing.push(handler);
    listeners.set(eventName, existing);
    return () => {
      const current = listeners.get(eventName) ?? [];
      listeners.set(
        eventName,
        current.filter((item) => item !== handler),
      );
    };
  },
);
const mockIsTauriAvailable = vi.fn(() => true);

vi.mock("@/lib/tauri", () => ({
  safeInvoke: (...args: unknown[]) => mockSafeInvoke(...args),
  safeListen: (...args: unknown[]) => mockSafeListen(...args),
  isTauriAvailable: () => mockIsTauriAvailable(),
}));

import AskUserToolCallCard from "@/components/ask/AskUserToolCallCard.vue";
import WorkspaceComposer from "@/components/chat/WorkspaceComposer.vue";
import { useAskStore } from "@/stores/ask";
import { useRuntimeStore } from "@/stores/runtime";
import type { PendingApproval, PendingAsk } from "@/types/ask-plan";

async function emitTauriEvent(eventName: string, payload: unknown) {
  const handlers = listeners.get(eventName) ?? [];
  for (const handler of handlers) {
    handler({ payload });
  }
  await flushPromises();
}

function makePendingAsk(overrides: Partial<PendingAsk> = {}): PendingAsk {
  return {
    requestId: "req-ask-1",
    requestKind: "interaction",
    sessionId: "session-1",
    runId: "run-1",
    turnId: "turn-1",
    callId: "call-ask-1",
    version: 1,
    expiresAtMs: Date.now() + 60_000,
    state: "pending",
    prompt: "请选择下一步执行方案",
    options: ["方案 A", "方案 B"],
    ...overrides,
  };
}

function makePendingApproval(
  overrides: Partial<PendingApproval> = {},
): PendingApproval {
  return {
    requestId: "req-approval-1",
    requestKind: "approval",
    callId: "call-approval-1",
    runId: "run-1",
    turnId: "turn-1",
    sessionId: "session-1",
    descriptorId: "builtin:read",
    prompt: "需要批准访问工作区外文件 /tmp/secret.txt",
    options: { path: "/tmp/secret.txt" },
    version: 3,
    expiresAtMs: Date.now() + 60_000,
    state: "pending",
    ...overrides,
  } as PendingApproval;
}

function seedActiveTurn(
  runtimeStore: ReturnType<typeof useRuntimeStore>,
  options: {
    sessionId?: string;
    turnId?: string;
    assistantContent?: string;
  } = {},
) {
  const sessionId = options.sessionId ?? "session-1";
  const turnId = options.turnId ?? "turn-1";
  const assistantContent = options.assistantContent ?? "";

  runtimeStore.sessionId = sessionId;
  runtimeStore.activeTurnId = turnId;
  runtimeStore.isSubmitting = true;
  runtimeStore.messages = [
    {
      id: `user-${turnId}`,
      turnId,
      role: "user",
      content: "帮我继续处理任务",
      status: "done",
    },
    {
      id: `assistant-${turnId}`,
      turnId,
      role: "assistant",
      content: assistantContent,
      status: "streaming",
    },
  ] as typeof runtimeStore.messages;

  return runtimeStore.messages[1];
}

describe("Desktop Ask & Approval Resume Contract (Red Phase)", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    listeners.clear();
    mockSafeInvoke.mockReset();
    mockSafeListen.mockClear();
    mockIsTauriAvailable.mockReset();
    mockIsTauriAvailable.mockReturnValue(true);
    window.localStorage.clear();
  });

  afterEach(() => {
    vi.restoreAllMocks();
  });

  describe("Bug 1.1: no engineering text leak on turn:suspended", () => {
    it("keeps assistantMessage.content empty when suspended with English Ask control text", async () => {
      const runtimeStore = useRuntimeStore();
      await runtimeStore.initializeTurnEvents();

      const assistantMessage = seedActiveTurn(runtimeStore, {
        sessionId: "session-1",
        turnId: "turn-suspend-empty-en",
        assistantContent: "",
      });

      await emitTauriEvent("turn:suspended", {
        sessionId: "session-1",
        turnId: "turn-suspend-empty-en",
        runId: "run-1",
        fallbackReason: "control_outcome_pending",
        text: "Ask `control-482659869412` awaits a host answer before the run resumes.",
      });

      expect(assistantMessage.content).toBe("");
      expect(assistantMessage.content).not.toContain("control-482659869412");
      expect(assistantMessage.content).not.toContain("awaits a host answer");
      expect(runtimeStore.activeTurnId).toBeNull();
      expect(runtimeStore.isSubmitting).toBe(false);
    });

    it("preserves prior streamed assistant content when suspended with engineering text", async () => {
      const runtimeStore = useRuntimeStore();
      await runtimeStore.initializeTurnEvents();

      const priorText = "我需要确认一个细节。";
      const assistantMessage = seedActiveTurn(runtimeStore, {
        sessionId: "session-1",
        turnId: "turn-suspend-prior",
        assistantContent: priorText,
      });

      await emitTauriEvent("turn:suspended", {
        sessionId: "session-1",
        turnId: "turn-suspend-prior",
        runId: "run-1",
        fallbackReason: "control_outcome_pending",
        text: "Ask `control-482659869412` awaits a host answer before the run resumes.",
      });

      expect(assistantMessage.content).toBe(priorText);
      expect(assistantMessage.content).not.toContain("control-482659869412");
      expect(runtimeStore.activeTurnId).toBeNull();
      expect(runtimeStore.isSubmitting).toBe(false);
    });

    it("does not overwrite assistant content with Chinese control_outcome_pending fallback text", async () => {
      const runtimeStore = useRuntimeStore();
      await runtimeStore.initializeTurnEvents();

      const assistantMessage = seedActiveTurn(runtimeStore, {
        sessionId: "session-1",
        turnId: "turn-suspend-zh",
        assistantContent: "",
      });

      await emitTauriEvent("turn:suspended", {
        sessionId: "session-1",
        turnId: "turn-suspend-zh",
        runId: "run-1",
        fallbackReason: "control_outcome_pending",
        text: "工具调用进入控制请求状态，等待宿主应答后继续。",
      });

      expect(assistantMessage.content).toBe("");
      expect(assistantMessage.content).not.toContain("工具调用进入控制请求状态");
      expect(runtimeStore.activeTurnId).toBeNull();
      expect(runtimeStore.isSubmitting).toBe(false);
    });
  });

  describe("Bug 1.2: host-initiated continuation turn adoption", () => {
    it.each([
      "turn-ask-resume-run-1-123",
      "turn-approval-resume-run-1-456",
    ])(
      "adopts %s after turn:suspended and streams textDelta through completion",
      async (continuationTurnId) => {
        const runtimeStore = useRuntimeStore();
        await runtimeStore.initializeTurnEvents();

        seedActiveTurn(runtimeStore, {
          sessionId: "session-1",
          turnId: "turn-initial-1",
          assistantContent: "等待确认中。",
        });

        await emitTauriEvent("turn:suspended", {
          sessionId: "session-1",
          turnId: "turn-initial-1",
          runId: "run-1",
          fallbackReason: "control_outcome_pending",
          text: "Ask `control-482659869412` awaits a host answer before the run resumes.",
        });

        expect(runtimeStore.activeTurnId).toBeNull();
        expect(runtimeStore.isSubmitting).toBe(false);

        await emitTauriEvent("turn:started", {
          sessionId: "session-1",
          turnId: continuationTurnId,
          runId: "run-1",
        });

        expect(runtimeStore.activeTurnId).toBe(continuationTurnId);
        expect(runtimeStore.isSubmitting).toBe(true);

        await emitTauriEvent("turn:delta", {
          sessionId: "session-1",
          turnId: continuationTurnId,
          textDelta: "已收到确认，",
        });
        await emitTauriEvent("turn:delta", {
          sessionId: "session-1",
          turnId: continuationTurnId,
          textDelta: "继续完成任务。",
        });

        await emitTauriEvent("turn:completed", {
          sessionId: "session-1",
          turnId: continuationTurnId,
          runId: "run-1",
          text: "已收到确认，继续完成任务。",
        });

        const assistantMessages = runtimeStore.messages.filter(
          (m) => m.role === "assistant",
        );
        const latestAssistant = assistantMessages[assistantMessages.length - 1];
        expect(latestAssistant?.content).toContain("已收到确认，继续完成任务。");
        expect(runtimeStore.activeTurnId).toBeNull();
        expect(runtimeStore.isSubmitting).toBe(false);
      },
    );

    it("ignores turn:started from a different sessionId and does not hijack activeTurnId", async () => {
      const runtimeStore = useRuntimeStore();
      await runtimeStore.initializeTurnEvents();

      runtimeStore.sessionId = "session-1";
      runtimeStore.activeTurnId = null;
      runtimeStore.isSubmitting = false;

      await emitTauriEvent("turn:started", {
        sessionId: "session-other",
        turnId: "turn-ask-resume-other-999",
        runId: "run-other",
      });

      expect(runtimeStore.activeTurnId).toBeNull();
      expect(runtimeStore.isSubmitting).toBe(false);
    });
  });

  describe("Bug 1.3: user answer message rendering & Ask card answer display", () => {
    it("appends deduplicated user message and adopts resumeTurnId on bound graph_resume_ask", async () => {
      const runtimeStore = useRuntimeStore();
      const askStore = useAskStore();
      runtimeStore.sessionId = "session-1";
      runtimeStore.messages = [];
      askStore.sessionId = "session-1";

      const request = makePendingAsk({
        requestId: "req-ask-bound-1",
        callId: "call-ask-bound-1",
        runId: "run-1",
        turnId: "turn-1",
        version: 1,
      });
      askStore.pendingAsks = [request];

      mockSafeInvoke.mockImplementation(async (cmd: string) => {
        if (cmd === "ask_answer") {
          return { accepted: true };
        }
        if (cmd === "graph_list_ask_waits") {
          return [
            {
              requestId: request.requestId,
              expectedVersion: 1,
              runId: request.runId,
              turnId: request.turnId,
              callId: request.callId,
              toolName: "Ask",
              createdAtMs: 0,
            },
          ];
        }
        if (cmd === "graph_resume_ask") {
          return {
            resumed: true,
            resumeTurnId: "turn-ask-resume-1",
            resumeTriggered: true,
          };
        }
        return {};
      });

      const adoptSpy = vi.spyOn(runtimeStore, "adoptHostTurn");

      await askStore.answer(request, "继续执行");
      askStore.pendingAsks = [request];
      await askStore.answer(request, "继续执行");

      const answerMsgs = runtimeStore.messages.filter(
        (m) => m.id === `ask-answer-${request.requestId}`,
      );
      expect(answerMsgs).toHaveLength(1);
      expect(answerMsgs[0].role).toBe("user");
      expect(answerMsgs[0].content).toBe("继续执行");

      expect(askStore.getAnsweredText(request.callId, request.requestId)).toBe(
        "继续执行",
      );
      expect(adoptSpy).toHaveBeenCalledWith("turn-ask-resume-1", "run-1");
      expect(runtimeStore.activeTurnId).toBe("turn-ask-resume-1");
    });

    it("formats object answer value { answer } and adopts resumeTurnId on session_injection", async () => {
      const runtimeStore = useRuntimeStore();
      const askStore = useAskStore();
      runtimeStore.sessionId = "session-1";
      runtimeStore.messages = [];
      askStore.sessionId = "session-1";

      const request = makePendingAsk({
        requestId: "req-ask-inj-1",
        callId: "call-ask-inj-1",
        runId: "run-2",
        turnId: "turn-2",
        version: 1,
      });
      askStore.pendingAsks = [request];

      mockSafeInvoke.mockImplementation(async (cmd: string) => {
        if (cmd === "ask_answer") {
          return {
            landed: "session_injection",
            idleTurnTriggered: true,
            resumeTurnId: "turn-ask-injection-1",
          };
        }
        if (cmd === "graph_list_ask_waits") {
          return [];
        }
        return {};
      });

      const adoptSpy = vi.spyOn(runtimeStore, "adoptHostTurn");

      await askStore.answer(request, { answer: "方案 A" });

      const answerMsg = runtimeStore.messages.find(
        (m) => m.id === `ask-answer-${request.requestId}`,
      );
      expect(answerMsg).toBeDefined();
      expect(answerMsg?.role).toBe("user");
      expect(answerMsg?.content).toBe("方案 A");

      expect(askStore.getAnsweredText(request.callId, request.requestId)).toBe(
        "方案 A",
      );
      expect(adoptSpy).toHaveBeenCalledWith("turn-ask-injection-1", "run-2");
      expect(runtimeStore.activeTurnId).toBe("turn-ask-injection-1");
    });

    it("renders the user's submitted answer in AskUserToolCallCard when no longer pending", async () => {
      const runtimeStore = useRuntimeStore();
      const askStore = useAskStore();
      runtimeStore.sessionId = "session-1";
      askStore.sessionId = "session-1";

      const request = makePendingAsk({
        requestId: "req-card-1",
        callId: "call-card-1",
        runId: "run-1",
        turnId: "turn-1",
        prompt: "请选择部署环境",
      });
      askStore.pendingAsks = [request];

      mockSafeInvoke.mockImplementation(async (cmd: string) => {
        if (cmd === "ask_answer") {
          return { accepted: true };
        }
        if (cmd === "graph_list_ask_waits") {
          return [
            {
              requestId: request.requestId,
              expectedVersion: 1,
              runId: request.runId,
              turnId: request.turnId,
              callId: request.callId,
              toolName: "Ask",
              createdAtMs: 0,
            },
          ];
        }
        if (cmd === "graph_resume_ask") {
          return {
            resumed: true,
            resumeTurnId: "turn-ask-resume-card-1",
            resumeTriggered: true,
          };
        }
        return {};
      });

      await askStore.answer(request, "方案 A");

      const wrapper = mount(AskUserToolCallCard, {
        props: {
          tool: {
            toolName: "Ask",
            callId: request.callId,
            runId: request.runId,
            status: "done",
            arguments: { question: request.prompt },
          },
          turnActive: false,
        },
      });
      await flushPromises();

      expect(wrapper.text()).toContain("方案 A");
    });
  });

  describe("Bug 2.6: desktop frontend pending approvals", () => {
    it("refresh({ sessionId }) loads pendingApprovals via control_list_pending_approvals", async () => {
      const askStore = useAskStore();
      const approval = makePendingApproval({
        requestId: "req-app-list-1",
        sessionId: "session-1",
      });

      mockSafeInvoke.mockImplementation(async (cmd: string) => {
        if (cmd === "control_list_pending_approvals") {
          return [approval];
        }
        return [];
      });

      await askStore.refresh({ sessionId: "session-1" });

      expect(mockSafeInvoke).toHaveBeenCalledWith(
        "control_list_pending_approvals",
        { sessionId: "session-1" },
      );
      expect(askStore.pendingApprovals).toHaveLength(1);
      expect(askStore.pendingApprovals[0].requestId).toBe("req-app-list-1");
    });

    it("does not invoke control_list_pending_approvals when sessionId is empty", async () => {
      const askStore = useAskStore();
      mockSafeInvoke.mockResolvedValue([]);

      await askStore.refresh({ sessionId: "" });

      expect(mockSafeInvoke).not.toHaveBeenCalledWith(
        "control_list_pending_approvals",
        expect.anything(),
      );
    });

    it("approveApproval sends decision and sessionId, removes optimistically, and adopts resumeTurnId", async () => {
      const runtimeStore = useRuntimeStore();
      const askStore = useAskStore();
      runtimeStore.sessionId = "session-1";
      askStore.sessionId = "session-1";

      const approval = makePendingApproval({
        requestId: "req-app-approve-1",
        sessionId: "session-1",
        runId: "run-1",
        version: 4,
      });
      askStore.pendingApprovals = [approval];

      mockSafeInvoke.mockResolvedValue({
        approved: true,
        resumeTurnId: "turn-approval-resume-1",
        resumeTriggered: true,
      });

      const adoptSpy = vi.spyOn(runtimeStore, "adoptHostTurn");

      await askStore.approveApproval(approval, "allow_once");

      expect(mockSafeInvoke).toHaveBeenCalledWith("control_approve_request", {
        requestId: "req-app-approve-1",
        expectedVersion: 4,
        version: 4,
        sessionId: "session-1",
        decision: "allow_once",
      });
      expect(askStore.pendingApprovals).toHaveLength(0);
      expect(askStore.approvingRequestId).toBeNull();
      expect(adoptSpy).toHaveBeenCalledWith("turn-approval-resume-1", "run-1");
      expect(runtimeStore.activeTurnId).toBe("turn-approval-resume-1");
    });

    it("approveApproval returns null, sets error, and restores pendingApproval on non-stale error", async () => {
      const runtimeStore = useRuntimeStore();
      const askStore = useAskStore();
      runtimeStore.sessionId = "session-1";
      askStore.sessionId = "session-1";

      const approval = makePendingApproval({
        requestId: "req-app-fail-1",
        sessionId: "session-1",
        version: 2,
      });
      askStore.pendingApprovals = [approval];

      mockSafeInvoke.mockRejectedValue(new Error("network_timeout"));

      const result = await askStore.approveApproval(approval, "allow_session");

      expect(result).toBeNull();
      expect(askStore.error).toBeTruthy();
      expect(askStore.pendingApprovals).toHaveLength(1);
      expect(askStore.pendingApprovals[0].requestId).toBe("req-app-fail-1");
      expect(askStore.approvingRequestId).toBeNull();
    });

    it("denyApproval invokes control_cancel_approval_request with sessionId, removes optimistically, and adopts resumeTurnId", async () => {
      const runtimeStore = useRuntimeStore();
      const askStore = useAskStore();
      runtimeStore.sessionId = "session-1";
      askStore.sessionId = "session-1";

      const approval = makePendingApproval({
        requestId: "req-app-deny-1",
        sessionId: "session-1",
        runId: "run-1",
        version: 5,
      });
      askStore.pendingApprovals = [approval];

      mockSafeInvoke.mockResolvedValue({
        cancelled: true,
        resumeTurnId: "turn-approval-deny-resume-1",
        resumeTriggered: true,
      });

      const adoptSpy = vi.spyOn(runtimeStore, "adoptHostTurn");

      await askStore.denyApproval(approval);

      expect(mockSafeInvoke).toHaveBeenCalledWith(
        "control_cancel_approval_request",
        {
          requestId: "req-app-deny-1",
          expectedVersion: 5,
          version: 5,
          sessionId: "session-1",
        },
      );
      expect(askStore.pendingApprovals).toHaveLength(0);
      expect(askStore.denyingApprovalRequestId).toBeNull();
      expect(adoptSpy).toHaveBeenCalledWith(
        "turn-approval-deny-resume-1",
        "run-1",
      );
      expect(runtimeStore.activeTurnId).toBe("turn-approval-deny-resume-1");
    });

    it("WorkspaceComposer hides approval UI for other sessions and dispatches Allow Once / Allow Session / Deny for current session", async () => {
      const runtimeStore = useRuntimeStore();
      const askStore = useAskStore();
      runtimeStore.sessionId = "session-current";
      askStore.sessionId = "session-current";
      mockSafeInvoke.mockResolvedValue([]);

      const otherSessionApproval = makePendingApproval({
        requestId: "req-app-other",
        sessionId: "session-other",
      });
      askStore.pendingApprovals = [otherSessionApproval];

      const wrapper = mount(WorkspaceComposer, {
        props: {
          showReasoningContent: false,
          canUndoLastTurn: false,
          undoShortcutLabel: "Ctrl+Z",
          handleComposerKeydown: () => {},
          handlePrimaryAction: () => {},
          handleUndoLastTurn: () => {},
          setComposerShellRef: () => {},
        },
        global: {
          stubs: {
            Teleport: true,
            Transition: true,
            TooltipRoot: { template: "<div><slot /></div>" },
            TooltipTrigger: { template: "<div><slot /></div>" },
            TooltipPortal: { template: "<div><slot /></div>" },
            TooltipContent: { template: "<div><slot /></div>" },
          },
        },
      });
      await flushPromises();

      expect(
        wrapper.find('[data-testid="composer-approval-container"]').exists(),
      ).toBe(false);

      const currentApproval = makePendingApproval({
        requestId: "req-app-current",
        sessionId: "session-current",
        version: 7,
      });
      askStore.pendingApprovals = [currentApproval];
      await flushPromises();

      const container = wrapper.find(
        '[data-testid="composer-approval-container"]',
      );
      expect(container.exists()).toBe(true);

      const approveSpy = vi
        .spyOn(askStore, "approveApproval")
        .mockResolvedValue(null);
      const denySpy = vi
        .spyOn(askStore, "denyApproval")
        .mockResolvedValue(null);

      await wrapper
        .find('[data-testid="composer-approval-allow-once"]')
        .trigger("click");
      expect(approveSpy).toHaveBeenCalledWith(currentApproval, "allow_once");

      await wrapper
        .find('[data-testid="composer-approval-allow-session"]')
        .trigger("click");
      expect(approveSpy).toHaveBeenCalledWith(currentApproval, "allow_session");

      await wrapper
        .find('[data-testid="composer-approval-deny"]')
        .trigger("click");
      expect(denySpy).toHaveBeenCalledWith(currentApproval);
    });
  });
});

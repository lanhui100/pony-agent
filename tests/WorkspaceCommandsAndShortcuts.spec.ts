import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { ref } from "vue";
import { useWorkspaceCommandsAndShortcuts } from "@/components/home-workspace/useWorkspaceCommandsAndShortcuts";
import { useGoalStore } from "@/stores/goal";
import { usePlanStore } from "@/stores/plan";
import { useTeamStore } from "@/stores/team";
import { useWorkspacePanelsStore } from "@/stores/workspace-panels";

vi.mock("@/stores/runtime/orchestration", () => ({
  compactRuntimeSession: vi.fn(async () => ({ compacted: true, removedTurns: 2, retainedTurns: 3 })),
  startGoalRound: vi.fn(async () => true),
  steerRuntimeTurn: vi.fn(async () => ({ turnId: "turn-1", accepted: true })),
}));

import { compactRuntimeSession, steerRuntimeTurn } from "@/stores/runtime/orchestration";

describe("useWorkspaceCommandsAndShortcuts", () => {
  beforeEach(() => {
    setActivePinia(createPinia());
    vi.clearAllMocks();
  });

  function setup(overrides?: { isSubmitting?: boolean; draft?: string; mode?: string }) {
    const isSubmitting = ref(overrides?.isSubmitting ?? false);
    const draftMessage = ref(overrides?.draft ?? "");
    const activeTurnId = ref<string | null>("turn-1");
    const agentRuntimeStatus = ref<{ mode?: string } | null>({ mode: overrides?.mode ?? "responding" });
    const phase = ref("streaming");
    const sessionId = ref("sess-1");
    const showShortcutsModal = ref(false);

    const runtimeStore = {
      sessionId: "sess-1",
      get draftMessage() {
        return draftMessage.value;
      },
      set draftMessage(val: string) {
        draftMessage.value = val;
      },
      get isSubmitting() {
        return isSubmitting.value;
      },
      activeTurnStartedAtMs: 1000,
      setDraftMessage: vi.fn((val: string) => {
        draftMessage.value = val;
      }),
      setSessionNotice: vi.fn(),
      submitTurn: vi.fn(async () => {}),
      stopTurn: vi.fn(async () => {}),
      messages: [] as Array<Record<string, unknown>>,
      queueDeliveryMode: "steer" as "queue" | "steer",
      enqueueMessage: vi.fn(),
      toggleQueueDeliveryMode: vi.fn(function (this: { queueDeliveryMode: "queue" | "steer" }) {
        this.queueDeliveryMode = this.queueDeliveryMode === "queue" ? "steer" : "queue";
      }),
      recallLastUserMessage: vi.fn(() => "prev msg"),
    };

    const handleUndoLastTurn = vi.fn(async () => {});
    const setAutoFollowEnabled = vi.fn();
    const handleTimelineScrollToTop = vi.fn();
    const handleTimelineScrollToBottom = vi.fn();
    const handleNavigateTurn = vi.fn();

    const api = useWorkspaceCommandsAndShortcuts({
      runtimeStore: runtimeStore as never,
      isSubmitting,
      draftMessage,
      activeTurnId,
      agentRuntimeStatus,
      phase,
      sessionId,
      showShortcutsModal,
      handleUndoLastTurn,
      setAutoFollowEnabled,
      handleTimelineScrollToTop,
      handleTimelineScrollToBottom,
      handleNavigateTurn,
    });

    return {
      api,
      runtimeStore,
      isSubmitting,
      draftMessage,
      activeTurnId,
      phase,
      showShortcutsModal,
      handleUndoLastTurn,
      setAutoFollowEnabled,
      handleTimelineScrollToTop,
      handleTimelineScrollToBottom,
      handleNavigateTurn,
    };
  }

  it("steers active turn optimistically on Enter while submitting even when queueDeliveryMode is queue", async () => {
    const { api, runtimeStore, draftMessage, setAutoFollowEnabled } = setup({
      isSubmitting: true,
      draft: "follow up",
    });
    runtimeStore.queueDeliveryMode = "queue";
    const event = new KeyboardEvent("keydown", { key: "Enter", cancelable: true });
    api.handleComposerKeydown(event);
    await Promise.resolve();
    await Promise.resolve();
    expect(steerRuntimeTurn).toHaveBeenCalledWith("turn-1", "follow up");
    expect(runtimeStore.enqueueMessage).not.toHaveBeenCalled();
    expect(draftMessage.value).toBe("");
    expect(setAutoFollowEnabled).toHaveBeenCalledTimes(1);
    expect(runtimeStore.messages).toHaveLength(1);
    expect(runtimeStore.messages[0]).toMatchObject({ role: "user", content: "follow up", turnId: "turn-1", status: "done" });
  });

  it("executes /plan, /tasks, /compact, and /goal through store actions", async () => {
    const { api, runtimeStore, draftMessage } = setup();
    const planStore = usePlanStore();
    const goalStore = useGoalStore();
    const teamStore = useTeamStore();
    const panelsStore = useWorkspacePanelsStore();

    vi.spyOn(planStore, "setMode").mockResolvedValue(undefined as never);
    vi.spyOn(goalStore, "executeGoalCommand").mockResolvedValue({
      action: "set",
      message: "ok",
      goal: { goalId: "g1" },
    } as never);

    draftMessage.value = "/plan";
    await api.handlePrimaryAction();
    expect(planStore.setMode).toHaveBeenCalledWith("sess-1", true);
    expect(panelsStore.activePanel).toBe("plan");

    draftMessage.value = "/tasks";
    await api.handlePrimaryAction();
    expect(runtimeStore.setSessionNotice).toHaveBeenCalledWith("当前暂无 Team 任务");

    teamStore.tasks = [{ id: "t1" } as never];
    draftMessage.value = "/tasks";
    await api.handlePrimaryAction();
    expect(panelsStore.activePanel).toBe("tasks");

    draftMessage.value = "/compact";
    await api.handlePrimaryAction();
    expect(compactRuntimeSession).toHaveBeenCalledWith("sess-1", true);

    draftMessage.value = "/goal ship feature";
    await api.handlePrimaryAction();
    expect(goalStore.executeGoalCommand).toHaveBeenCalledWith("sess-1", "ship feature");
    expect(panelsStore.activePanel).toBe("goal");
  });

  it("handles window keyboard shortcuts and double-Escape stop sequence", () => {
    const {
      api,
      runtimeStore,
      showShortcutsModal,
      handleTimelineScrollToTop,
      handleTimelineScrollToBottom,
      handleNavigateTurn,
    } = setup({ isSubmitting: true, mode: "responding" });

    api.handleWindowKeydown(new KeyboardEvent("keydown", { key: "h", ctrlKey: true, cancelable: true }));
    expect(showShortcutsModal.value).toBe(true);

    api.handleWindowKeydown(new KeyboardEvent("keydown", { key: "t", ctrlKey: true, cancelable: true }));
    expect(handleTimelineScrollToTop).toHaveBeenCalledTimes(1);

    api.handleWindowKeydown(new KeyboardEvent("keydown", { key: "b", ctrlKey: true, cancelable: true }));
    expect(handleTimelineScrollToBottom).toHaveBeenCalledTimes(1);

    api.handleWindowKeydown(new KeyboardEvent("keydown", { key: "ArrowUp", altKey: true, cancelable: true }));
    expect(handleNavigateTurn).toHaveBeenCalledWith(-1);

    api.handleWindowKeydown(new KeyboardEvent("keydown", { key: "ArrowDown", altKey: true, cancelable: true }));
    expect(handleNavigateTurn).toHaveBeenCalledWith(1);

    api.handleWindowKeydown(new KeyboardEvent("keydown", { key: "Escape", cancelable: true }));
    expect(runtimeStore.stopTurn).not.toHaveBeenCalled();
    api.handleWindowKeydown(new KeyboardEvent("keydown", { key: "Escape", cancelable: true }));
    expect(runtimeStore.stopTurn).toHaveBeenCalledTimes(1);
  });

  it("always steers directly while submitting, migrates pre-steer buckets safely, and handles guards/errors", async () => {
    const { api, runtimeStore, draftMessage, activeTurnId, phase, setAutoFollowEnabled } = setup({
      isSubmitting: true,
      mode: "responding",
    });

    // 1. Pre-steer migration: non-empty assistant + tool message migrated with unique ids; empty assistant pruned
    runtimeStore.queueDeliveryMode = "queue";
    runtimeStore.messages.push(
      { id: "user-turn-1", role: "user", content: "initial", turnId: "turn-1", status: "done" },
      { id: "tool-turn-1-call1", role: "tool", content: "ok", turnId: "turn-1", status: "done" },
      { id: "assistant-turn-1", role: "assistant", content: "partial answer", turnId: "turn-1", status: "streaming" }
    );
    draftMessage.value = "运行中直接插队内容";
    await api.handlePrimaryAction();
    expect(steerRuntimeTurn).toHaveBeenCalledWith("turn-1", "运行中直接插队内容");
    expect(runtimeStore.enqueueMessage).not.toHaveBeenCalled();
    expect(draftMessage.value).toBe("");
    expect(setAutoFollowEnabled).toHaveBeenCalledTimes(1);
    expect(runtimeStore.messages).toHaveLength(4);
    expect(String(runtimeStore.messages[0]?.turnId)).toMatch(/^turn-1-pre-steer-/);
    expect(String(runtimeStore.messages[1]?.id)).toMatch(/^tool-turn-1-call1-pre-steer-/);
    expect(String(runtimeStore.messages[2]?.id)).toMatch(/^assistant-turn-1-pre-steer-/);
    expect(runtimeStore.messages[2]?.status).toBe("done");
    expect(runtimeStore.messages[3]).toMatchObject({
      role: "user",
      content: "运行中直接插队内容",
      turnId: "turn-1",
      status: "done",
    });

    // 2. Empty assistant placeholder is spliced out on subsequent steer
    runtimeStore.messages.push({
      id: "assistant-turn-1",
      role: "assistant",
      content: "   ",
      reasoningContent: "",
      turnId: "turn-1",
      status: "streaming",
    });
    draftMessage.value = "第二次插队";
    await api.handlePrimaryAction();
    expect(runtimeStore.messages.some((m) => m.id === "assistant-turn-1")).toBe(false);
    expect(runtimeStore.messages[runtimeStore.messages.length - 1]).toMatchObject({
      role: "user",
      content: "第二次插队",
      turnId: "turn-1",
      status: "done",
    });

    // 3. Backend accepted=false preserves draft and notifies
    vi.mocked(steerRuntimeTurn).mockResolvedValueOnce({ turnId: "turn-1", accepted: false });
    draftMessage.value = "收口竞态草稿";
    await api.handlePrimaryAction();
    expect(draftMessage.value).toBe("收口竞态草稿");
    expect(runtimeStore.setSessionNotice).toHaveBeenCalledWith("本轮正在收口，请稍候再发送");

    // 4. IPC rejection preserves draft and notifies
    vi.mocked(steerRuntimeTurn).mockRejectedValueOnce(new Error("ipc timeout"));
    draftMessage.value = "插队失败应保留草稿";
    await api.handlePrimaryAction();
    expect(draftMessage.value).toBe("插队失败应保留草稿");
    expect(runtimeStore.setSessionNotice).toHaveBeenCalledWith("插队发送失败，请稍后重试");

    // 5. Missing activeTurnId guard
    activeTurnId.value = null;
    draftMessage.value = "无活跃轮次";
    await api.handlePrimaryAction();
    expect(draftMessage.value).toBe("无活跃轮次");
    expect(runtimeStore.setSessionNotice).toHaveBeenCalledWith("本轮正在收口，请稍候再发送");

    // 6. Stopping phase guard
    activeTurnId.value = "turn-1";
    phase.value = "stopping";
    draftMessage.value = "停止中草稿";
    await api.handlePrimaryAction();
    expect(draftMessage.value).toBe("停止中草稿");
    expect(runtimeStore.setSessionNotice).toHaveBeenCalledWith("正在停止本轮，请稍候再发送");
  });
});

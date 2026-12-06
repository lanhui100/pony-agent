import { beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { ref } from "vue";
import { useWorkspaceCommandsAndShortcuts } from "@/components/home-workspace/useWorkspaceCommandsAndShortcuts";
import * as tauriLib from "@/lib/tauri";
import { useGoalStore } from "@/stores/goal";
import { usePlanStore } from "@/stores/plan";
import { useTeamStore } from "@/stores/team";
import { useWorkspacePanelsStore } from "@/stores/workspace-panels";

vi.mock("@/stores/runtime/orchestration", () => ({
  compactRuntimeSession: vi.fn(async () => ({ compacted: true, removedTurns: 2, retainedTurns: 3 })),
  startGoalRound: vi.fn(async () => true),
}));

import { compactRuntimeSession } from "@/stores/runtime/orchestration";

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
      enqueueMessage: vi.fn(),
      toggleQueueDeliveryMode: vi.fn(),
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
      showShortcutsModal,
      handleUndoLastTurn,
      setAutoFollowEnabled,
      handleTimelineScrollToTop,
      handleTimelineScrollToBottom,
      handleNavigateTurn,
    };
  }

  it("steers active turn optimistically on Enter while submitting, matching primary action", async () => {
    const invokeSpy = vi
      .spyOn(tauriLib, "safeInvoke")
      .mockResolvedValue({ turnId: "turn-1", accepted: true } as never);
    const { api, runtimeStore, draftMessage } = setup({ isSubmitting: true, draft: "follow up" });
    const event = new KeyboardEvent("keydown", { key: "Enter", cancelable: true });
    api.handleComposerKeydown(event);
    await Promise.resolve();
    await Promise.resolve();
    expect(invokeSpy).toHaveBeenCalledWith("steer_turn", {
      turnId: "turn-1",
      message: "follow up",
    });
    expect(draftMessage.value).toBe("");
    expect(runtimeStore.messages).toHaveLength(1);
    expect(runtimeStore.messages[0]).toMatchObject({ role: "user", content: "follow up", turnId: "turn-1", status: "done" });
    invokeSpy.mockRestore();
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

    api.handleWindowKeydown(new KeyboardEvent("keydown", { key: "s", altKey: true, cancelable: true }));
    expect(runtimeStore.toggleQueueDeliveryMode).toHaveBeenCalledTimes(1);

    api.handleWindowKeydown(new KeyboardEvent("keydown", { key: "Escape", cancelable: true }));
    expect(runtimeStore.stopTurn).not.toHaveBeenCalled();
    api.handleWindowKeydown(new KeyboardEvent("keydown", { key: "Escape", cancelable: true }));
    expect(runtimeStore.stopTurn).toHaveBeenCalledTimes(1);
  });
});

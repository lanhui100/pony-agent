import { nextTick, type Ref } from "vue";
import { isImeComposingEvent } from "@/lib/ime";
import type { useRuntimeStore } from "@/stores/runtime";
import { compactRuntimeSession, startGoalRound, steerRuntimeTurn } from "@/stores/runtime/orchestration";
import { usePlanStore } from "@/stores/plan";
import { useGoalStore } from "@/stores/goal";
import { useTeamStore } from "@/stores/team";
import { useAskStore } from "@/stores/ask";
import { useWorkspacePanelsStore } from "@/stores/workspace-panels";
import {
  describeCompactionOutcome,
  describeGoalOutcome,
  goalCommandArgs,
  parseSlashCommand,
  planCommandArgs,
  shouldAutoStartGoalRound,
  shouldCancelGoalInFlight,
  type DesktopSlashCommand,
} from "@/lib/chat/slash-commands";
import { extractErrorMessage } from "@/lib/error-utils";
import { StopSequenceState } from "@/lib/runtime/stop-sequence";

/** 斜杠命令在运行中被拒绝时的统一文案（Enter 与发送按钮共用）。 */
export const SLASH_COMMAND_BUSY_NOTICE = "当前正在运行，请等待本轮结束后再执行斜杠命令";

/**
 * wave-60 §C8：「流式」判据（双击 Esc 的准入条件）。
 *
 * 只认**正在流式输出**（思考 / 回复 / 重试）的轮次；工具执行态与非流式态不参与双击停止。
 * 与 Rust 侧 `stop_sequence.rs` 判据表对齐：窗口内同身份第 2 次才发**恰好一次**停止请求。
 */
const STOP_SEQUENCE_ELIGIBLE_MODES = new Set(["thinking", "responding", "retrying"]);

export interface UseWorkspaceCommandsAndShortcutsOptions {
  runtimeStore: ReturnType<typeof useRuntimeStore>;
  isSubmitting: Ref<boolean>;
  draftMessage: Ref<string>;
  activeTurnId: Ref<string | null | undefined>;
  agentRuntimeStatus: Ref<{ mode?: string } | null | undefined>;
  phase: Ref<string>;
  sessionId: Ref<string>;
  showShortcutsModal: Ref<boolean>;
  handleUndoLastTurn: () => Promise<void>;
  setAutoFollowEnabled: () => void;
  handleTimelineScrollToTop: () => void;
  handleTimelineScrollToBottom: () => void;
  handleNavigateTurn: (delta: -1 | 1) => void;
  toggleHideProcess?: () => void;
}

export function useWorkspaceCommandsAndShortcuts(
  options: UseWorkspaceCommandsAndShortcutsOptions
) {
  const {
    runtimeStore,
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
    toggleHideProcess
  } = options;

  const planStore = usePlanStore();
  const goalStore = useGoalStore();
  const teamStore = useTeamStore();
  const askStore = useAskStore();
  const workspacePanelsStore = useWorkspacePanelsStore();
  const stopSequenceState = new StopSequenceState();

  /**
   * C-8：桌面端斜杠命令通道 —— **唯一入口**，Enter 与发送按钮共用。
   *
   * 命中已知命令（`/plan`、`/tasks`、`/compact`、`/goal`）时不进入 `submitTurn`：
   * 先清空文本草稿（不动待发送附件），再按命令执行动作，反馈统一走
   * `runtimeStore.setSessionNotice()`（C-9，info 模式），不复用 sessionError。
   *
   * 运行中（isSubmitting）一律拒绝执行并给出统一提示：`/compact` 会在本轮进行中
   * 改写会话历史，`/plan`、`/tasks` 的面板切换也与本轮状态无关，故三条命令同权拦截。
   * 守卫只在此处存在一份，禁止在调用方重复判定。
   */
  async function executeSlashCommand(command: DesktopSlashCommand) {
    // `/goal` 是唯一带语义参数的命令：必须在清空草稿**之前**留住原文（其余命令不用参数）。
    const commandInput = runtimeStore.draftMessage;

    if (isSubmitting.value && command !== "goal") {
      runtimeStore.setSessionNotice(SLASH_COMMAND_BUSY_NOTICE);
      return;
    }

    const wasSubmitting = isSubmitting.value;
    runtimeStore.draftMessage = "";
    runtimeStore.setSessionNotice(null);

    // `/plan` 与 `/plan off`：真正的 Plan 模式开关（写/执行硬拦截），不是「打开面板」。
    // 面板只是视图：进入时顺带铺开，退出时保持原样（用户可继续回看最近一次方案）。
    if (command === "plan") {
      const args = (planCommandArgs(commandInput) ?? "").trim().toLowerCase();
      const turnOff = args === "off";
      await planStore.setMode(runtimeStore.sessionId, !turnOff);
      if (planStore.error) {
        runtimeStore.setSessionNotice(planStore.error);
        return;
      }
      // 进入时把方案正文摆到眼前（幂等展开）；退出不收起，便于回看最近一次方案。
      workspacePanelsStore.openPanel("plan");
      runtimeStore.setSessionNotice(
        turnOff
          ? "已退出 Plan 模式：写/执行工具已解锁"
          : "已进入 Plan 模式：写/执行锁定，出方案后批准执行"
      );
      return;
    }

    if (command === "tasks") {
      if (teamStore.tasks.length === 0) {
        runtimeStore.setSessionNotice("当前暂无 Team 任务");
        return;
      }
      workspacePanelsStore.togglePanel("tasks");
      return;
    }

    // /goal：目标命令（语法/状态机真值源在 Rust `agent::goal_command`，前端接线渲染与自动起轮）。
    if (command === "goal") {
      try {
        const args = goalCommandArgs(commandInput);
        const outcome = await goalStore.executeGoalCommand(runtimeStore.sessionId, args);
        const baseNotice = describeGoalOutcome(outcome);
        runtimeStore.setSessionNotice(baseNotice);
        // 若是查看目标（无参数）或创建/编辑目标，自动展开目标面板
        if (!args || outcome.goal) {
          workspacePanelsStore.openPanel("goal");
        }
        if (shouldCancelGoalInFlight(outcome) && runtimeStore.isSubmitting) {
          await runtimeStore.stopTurn();
        } else if (shouldAutoStartGoalRound(outcome)) {
          if (wasSubmitting || runtimeStore.isSubmitting) {
            runtimeStore.setSessionNotice(`${baseNotice} · 将在当前轮次结束后继续推进`);
          } else if (askStore.hasPending) {
            runtimeStore.setSessionNotice(`${baseNotice} · 请先回答当前提问后继续`);
          } else {
            setAutoFollowEnabled();
            const started = await startGoalRound(
              runtimeStore,
              outcome.nextRoundPrompt!,
              outcome.nextRoundDisplay ?? null
            );
            if (started) {
              runtimeStore.setSessionNotice(`${baseNotice} · 自动续轮已启动`);
            }
          }
        }
      } catch (error) {
        const reason = extractErrorMessage(String(error)) ?? String(error);
        runtimeStore.setSessionNotice(`目标命令执行失败：${reason}`);
      }
      return;
    }

    // /compact：强制压缩当前会话上下文（真实压缩由后端 agent/compression.rs 执行）
    try {
      const outcome = await compactRuntimeSession(runtimeStore.sessionId, true);
      runtimeStore.setSessionNotice(describeCompactionOutcome(outcome));
    } catch (error) {
      const reason = extractErrorMessage(String(error)) ?? String(error);
      runtimeStore.setSessionNotice(`压缩失败：${reason}`);
    }
  }

  /** 读取当前草稿命中的斜杠命令；未命中返回 null（保持既有普通消息提交行为）。 */
  function resolveSlashCommand(): DesktopSlashCommand | null {
    return parseSlashCommand(runtimeStore.draftMessage);
  }

  /** 运行中直接插队发送（mid-turn steer）：UI 乐观上屏用户消息并注入后端运行中 turn。 */
  async function steerActiveTurn(rawText: string) {
    const trimmed = rawText.trim();
    if (!trimmed) {
      return;
    }
    if (phase.value === "stopping") {
      runtimeStore.setSessionNotice("正在停止本轮，请稍候再发送");
      return;
    }
    const turnId = activeTurnId.value;
    if (!turnId) {
      runtimeStore.setSessionNotice("本轮正在收口，请稍候再发送");
      return;
    }
    let resp: { accepted?: boolean } | null = null;
    try {
      resp = await steerRuntimeTurn(turnId, trimmed);
    } catch (error) {
      console.error("[steer] steerRuntimeTurn failed:", error);
      runtimeStore.setSessionNotice("插队发送失败，请稍后重试");
      return;
    }
    if (resp?.accepted) {
      draftMessage.value = "";
      // 将插队前属于本轮的既有消息迁移到独立的 pre-steer 分桶（保留原顺序与内容），
      // 再用活跃 turnId 推入新插队用户消息，确保 HomeWorkspace 按 turnId 分桶渲染时：
      // 1) 新回复严格渲染在插队用户气泡下方；2) 多次插队互不覆盖；3) token 统计只落到新气泡且严格满足 ChatMessage 类型。
      const stamp = `${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
      const preSteerTurnId = `${turnId}-pre-steer-${stamp}`;
      for (let i = runtimeStore.messages.length - 1; i >= 0; i -= 1) {
        const msg = runtimeStore.messages[i];
        if (msg.turnId !== turnId) {
          continue;
        }
        if (
          msg.id === `assistant-${turnId}` &&
          !msg.content.trim() &&
          !(msg.reasoningContent ?? "").trim()
        ) {
          runtimeStore.messages.splice(i, 1);
          continue;
        }
        msg.turnId = preSteerTurnId;
        if (msg.id === `assistant-${turnId}`) {
          msg.id = `assistant-${preSteerTurnId}`;
          msg.status = "done";
        }
      }
      runtimeStore.messages.push({
        id: `steer-${stamp}`,
        role: "user",
        content: trimmed,
        turnId,
        status: "done"
      });
      setAutoFollowEnabled();
      return;
    }
    runtimeStore.setSessionNotice("本轮正在收口，请稍候再发送");
  }

  async function deliverDuringActiveTurn(rawText: string) {
    const trimmed = rawText.trim();
    if (!trimmed) {
      return;
    }
    if (
      runtimeStore.queueDeliveryMode === "queue" &&
      typeof runtimeStore.enqueueMessage === "function"
    ) {
      runtimeStore.enqueueMessage(trimmed, "queue");
      draftMessage.value = "";
      runtimeStore.setSessionNotice("已加入发送队列，本轮结束后自动发送");
      return;
    }
    await steerActiveTurn(trimmed);
  }

  function canStopByDoubleEscape(): boolean {
    if (!isSubmitting.value) {
      return false;
    }
    // 已进入 stopping ⇒ 不再重复发请求（幂等由 store 的 phase 单一真源承担）。
    if (phase.value === "stopping") {
      return false;
    }
    return STOP_SEQUENCE_ELIGIBLE_MODES.has(agentRuntimeStatus.value?.mode ?? "");
  }

  /** wave-60 §C8：Esc 双击 → 触发一次 `stopTurn()`；第 1 次仅「上膛」。 */
  function handleStopSequenceEscape(event: KeyboardEvent) {
    if (!canStopByDoubleEscape()) {
      // 非流式 Esc 现有行为不变：不参与双击判定，也不拦截事件。
      stopSequenceState.reset();
      return;
    }
    event.preventDefault();
    const triggered = stopSequenceState.press(
      {
        sessionId: sessionId.value ?? null,
        turnId: activeTurnId.value ?? null,
        // generation 用本轮开始时间戳承载身份代次：同一 turnId 被重新拉起时也判为身份变化。
        generation: runtimeStore.activeTurnStartedAtMs ?? 0
      },
      Date.now()
    );
    if (!triggered) {
      return;
    }
    // 命中即发**一次**停止请求；`stopping` 态由 store 在同一微任务内落地（单一真源）。
    void runtimeStore.stopTurn();
  }

  function handleComposerKeydown(event: KeyboardEvent) {
    const isUndoShortcut =
      event.key.toLowerCase() === "z" &&
      (event.ctrlKey || event.metaKey) &&
      !event.shiftKey &&
      !event.altKey;
    if (isUndoShortcut) {
      // PA-135 冻结契约：输入框内 Ctrl/Cmd+Z 撤回上一轮对话（组合态亦可达）。
      event.preventDefault();
      void handleUndoLastTurn();
      return;
    }

    // 壳层历史回填：仅当输入框为空 + 裸 ArrowUp 时，回填最近一条用户消息。
    // 输入框非空 / 带修饰键时一律放行，保持原生（桌面=光标移动、多行编辑不受影响）。
    if (
      event.key === "ArrowUp" &&
      !event.shiftKey &&
      !event.altKey &&
      !event.ctrlKey &&
      !event.metaKey
    ) {
      if (
        runtimeStore.draftMessage.length === 0 &&
        !isImeComposingEvent(event)
      ) {
        const recalled = runtimeStore.recallLastUserMessage();
        if (recalled !== null) {
          event.preventDefault();
          runtimeStore.setDraftMessage(recalled);
          // 受控 textarea 更新后把光标移到末尾，便于继续编辑或直接发送。
          const target = event.target as HTMLTextAreaElement | null;
          void nextTick(() => {
            if (target && typeof target.setSelectionRange === "function") {
              const end = target.value.length;
              target.setSelectionRange(end, end);
            }
          });
        }
      }
      return;
    }

    if (event.key === "Enter" && !event.shiftKey) {
      // IME 组合中（中文候选确认等）不提交，避免误发送；
      // 统一复用 isImeComposingEvent（覆盖 isComposing 与 keyCode=229）。
      if (isImeComposingEvent(event)) {
        return;
      }
      event.preventDefault();
      // 契约 C5（P0 subsession-enter-bypasses-send-routing）：Enter 与发送按钮必须共用同一
      // 分流入口 —— 子会话视图下 Enter 绝不允许落到 submitTurn/steerActiveTurn。
      if (runtimeStore.subSessionTarget) {
        void handleSubSessionPrimaryAction();
        return;
      }
      // C-8：斜杠命令与发送按钮共用同一入口（运行中拒绝执行的守卫在 executeSlashCommand 内）。
      const slashCommand = resolveSlashCommand();
      if (slashCommand) {
        void executeSlashCommand(slashCommand);
        return;
      }
      if (isSubmitting.value) {
        if (draftMessage.value.trim().length > 0) {
          void deliverDuringActiveTurn(draftMessage.value);
        }
        return;
      }
      setAutoFollowEnabled();
      runtimeStore.submitTurn();
    }
  }

  function handleWindowKeydown(event: KeyboardEvent) {
    const target = event.target as HTMLElement | null;
    const isEditableTarget =
      target instanceof HTMLTextAreaElement ||
      target instanceof HTMLInputElement ||
      target?.isContentEditable === true;

    if (isEditableTarget && target !== document.activeElement) {
      return;
    }

    // wave-60 §C8：流式中双击 Esc ⇒ 停止本轮（窗口 `stop_sequence_ms`=500，同身份）。
    // 非流式态**不参与**双击判定、不 preventDefault —— 既有 Esc 语义（各弹窗/输入框）保持不变。
    if (event.key === "Escape") {
      handleStopSequenceEscape(event);
      return;
    }

    const isUndoShortcut =
      event.key.toLowerCase() === "z" &&
      (event.ctrlKey || event.metaKey) &&
      !event.shiftKey &&
      !event.altKey;
    if (isUndoShortcut && !isEditableTarget) {
      event.preventDefault();
      void handleUndoLastTurn();
      return;
    }

    // 全局 Alt+S：切换排队 (Queue) 与插队 (Steer) 发送模式
    if (event.altKey && event.key.toLowerCase() === "s") {
      event.preventDefault();
      runtimeStore.toggleQueueDeliveryMode();
      runtimeStore.setSessionNotice(
        runtimeStore.queueDeliveryMode === "queue"
          ? "已切换为排队模式（运行中发送将进入队列）"
          : "已切换为插队模式（运行中发送将立即插队）"
      );
      return;
    }

    // 会话时间线快速导航（组合键同时可作为「用户滚动意图」，由滚动事件接管自动跟随）：
    //   Ctrl/Cmd+T：滚动到会话顶部；Ctrl/Cmd+B：滚动到会话底部（最新）；
    //   Alt+↑：跳到上一轮；Alt+↓：跳到下一轮。
    // IME 组合态（isComposing / keyCode 229）不参与，避免吞掉候选词输入。
    if (!event.isComposing && event.keyCode !== 229) {
      const hasPrimaryModifier = event.ctrlKey || event.metaKey;

      if (hasPrimaryModifier && !event.altKey && !event.shiftKey) {
        const key = event.key.toLowerCase();
        // 可编辑区口径：Ctrl/Cmd+G / T / B / O 与上面的 Ctrl+Z 一致 —— 焦点在输入框内时
        // 不劫持浏览器/输入法原生行为（如 Ctrl+G「查找下一个」）。
        // 唯一例外是 Ctrl/Cmd+H：帮助面板必须在**任何焦点**下都能呼出（用户需随时查快捷键），
        // 这是有意差异，勿按其它组合键口径「对齐」掉。
        if (isEditableTarget && key !== "h") {
          return;
        }
        if (key === "h") {
          event.preventDefault();
          showShortcutsModal.value = !showShortcutsModal.value;
          return;
        }
        if (key === "g") {
          event.preventDefault();
          workspacePanelsStore.toggleGoal();
          if (workspacePanelsStore.activePanel === "goal" && !goalStore.hasGoal) {
            runtimeStore.setSessionNotice("当前会话暂无目标，可通过 /goal <目标> 创建");
          }
          return;
        }
        if (key === "t") {
          event.preventDefault();
          handleTimelineScrollToTop();
          return;
        }
        if (key === "b") {
          event.preventDefault();
          handleTimelineScrollToBottom();
          return;
        }
        if (key === "o") {
          event.preventDefault();
          toggleHideProcess?.();
          return;
        }
      }

      if (event.altKey && !hasPrimaryModifier && !event.shiftKey) {
        if (event.key === "ArrowUp") {
          event.preventDefault();
          handleNavigateTurn(-1);
          return;
        }
        if (event.key === "ArrowDown") {
          event.preventDefault();
          handleNavigateTurn(1);
          return;
        }
      }
    }
  }

  /**
   * 契约 C5：子会话视图下的主操作（**发送按钮与 Enter 共用这一个入口**）。
   *
   * 为什么必须共用：Enter 曾经直接落到 `submitTurn()` / `steerActiveTurn()`，把子会话 id
   * 当主会话提交（P0 `subsession-enter-bypasses-send-routing`）。任何新增的提交路径都必须
   * 先过这里，再谈斜杠命令与 submitTurn。
   *
   * 返回 `true` 表示「已由子会话语义接管」，调用方直接返回即可。
   */
  async function handleSubSessionPrimaryAction(): Promise<boolean> {
    const subTarget = runtimeStore.subSessionTarget;
    if (!subTarget) {
      return false;
    }
    if (subTarget.kind === "subagent") {
      // 只读视图：仅在运行中允许「停止」；已收口时按钮本身就是 disabled，这里再兜一层。
      if (isSubmitting.value && !draftMessage.value.trim()) {
        // 必须按子会话 id 精确取消（评审 P1）：子代理在独立 ExecutionControlRegistry 里跑，
        // 宿主的 stop_turn / stop_graph_run 命中不到它的 turnId。
        const stopped = await useTeamStore().interruptSubAgent(
          subTarget.parentSessionId,
          subTarget.sessionId
        );
        if (!stopped) {
          runtimeStore.setSessionNotice("停止子智能体失败，请稍后重试");
        }
      }
      return true;
    }
    // 队友：输入框内容经 `team_send_message` 投递进该队友收件箱（宿主归属校验在 core）。
    const text = draftMessage.value.trim();
    if (!text) {
      return true;
    }
    const teamStore = useTeamStore();
    // 稳定投递标识优先取打开时快照的 `sendTarget`，名册只是兜底 —— 名册按宿主会话作用域
    // 刷新，作用域被重置的那一小段时间里查不到成员，不能因此把发送判死（P1
    // `teammate-send-lost-after-roster-scope-reset`）。
    const member = teamStore.members.find(
      (item) => item.session_id === subTarget.sessionId
    );
    const target = subTarget.sendTarget?.trim() || member?.target?.trim() || "";
    if (!target) {
      runtimeStore.setSessionNotice("该队友已不在名册中，无法发送");
      return true;
    }
    // IPC 归 store（前端分层契约：组件禁直调 safeInvoke）；宿主 id 取 parentSessionId，
    // 因为此刻 `sessionId` 已是子会话 id。
    const delivered = await teamStore.sendTeammateMessage(
      subTarget.parentSessionId,
      target,
      text
    );
    if (!delivered) {
      runtimeStore.setSessionNotice("投递失败，请稍后重试");
      return true;
    }
    runtimeStore.setDraftMessage("");
    runtimeStore.setSessionNotice(`已投递给 ${member?.name ?? target}`);
    return true;
  }

  async function handlePrimaryAction() {
    // 契约 C5：子会话视图下主按钮语义按类型分流（**必须**在斜杠命令与 submitTurn 之前判）。
    if (await handleSubSessionPrimaryAction()) {
      return;
    }
    // C-8：发送按钮同样走斜杠命令唯一入口（运行中拒绝执行的守卫在 executeSlashCommand 内）。
    const slashCommand = resolveSlashCommand();
    if (slashCommand) {
      await executeSlashCommand(slashCommand);
      return;
    }

    if (isSubmitting.value) {
      // 正在运行/忙碌时，如果用户在输入框有内容，按当前投递模式排队或插队注入当前轮次
      if (draftMessage.value.trim().length > 0) {
        await deliverDuringActiveTurn(draftMessage.value);
        return;
      }

      // wave-60 §C7：停止请求被受理后 由 store 在同一微任务内置 `phase="stopping"`
      // （单一真源），此处不再维护第二份「已请求停止」的组件内状态（补遗 v2 A7 死变量已删除）。
      await runtimeStore.stopTurn();
      return;
    }

    setAutoFollowEnabled();
    await runtimeStore.submitTurn();
  }

  function resetStopSequence() {
    stopSequenceState.reset();
  }

  return {
    handleComposerKeydown,
    handleWindowKeydown,
    handlePrimaryAction,
    resetStopSequence
  };
}

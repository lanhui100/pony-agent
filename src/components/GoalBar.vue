<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { storeToRefs } from "pinia";
import {
  Target,
  Pause,
  Play,
  CheckCircle2,
  AlertCircle,
  LoaderCircle,
  ChevronRight,
} from "lucide-vue-next";
import { isTauriAvailable, safeInvoke, safeListen } from "@/lib/tauri";
import { refreshForTurn, useGoalStore } from "@/stores/goal";
import Badge from "@/components/ui/Badge.vue";
import Button from "@/components/ui/Button.vue";

const props = withDefaults(
  defineProps<{
    sessionId?: string;
    /**
     * 折叠/展开受控值。
     *
     * - `undefined`（未传）：非受控模式 —— 有目标即渲染并展开，无目标不渲染
     *   （保持 GoalBar 既有冻结契约：`tests/GoalBar.spec.ts` 要求 currentGoal 为 null 时不出现 `goal-bar`）。
     * - `true` / `false`（显式传入）：受控模式 —— 无目标时也可渲染空态引导
     *   （快捷键 Ctrl/Cmd+G 打开 Goal 面板的入口）。
     */
    open?: boolean;
  }>(),
  {
    sessionId: "default",
    open: undefined
  }
);

const emit = defineEmits<{
  toggle: [];
}>();

const goalStore = useGoalStore();
const { currentGoal, updating, isBlocked, isActive, isPaused, isCompleted } =
  storeToRefs(goalStore);

/** 受控/非受控统一展开态：未传 `open` 时默认展开（有目标时的既有行为）。 */
const isOpen = computed(() => (props.open === undefined ? true : props.open));

/** 渲染条件：有目标，或显式要求展开（无目标时的空态引导）。 */
const shouldRender = computed(() => currentGoal.value !== null || props.open === true);

// Wave-1 C6：GoalBar 在 sessionId 变化、turn 结束（runtime 侧统一刷新）、
// `goal://changed` / `goal://round` / `goal://cleared` 事件后以真实 sessionId 刷新。
// 三个事件都由后端在**写盘成功后**发射（B130：`src-tauri/src/goal_events.rs`），
// 长跑目标期间 `goal://round` 能让轮次计数即时前进；`clear` 后 `goal://cleared` 立即收起面板。
type GoalChangedEventPayload = { sessionId?: string };
type GoalRoundEventPayload = { round?: number; status?: string };
type GoalClearedEventPayload = { sessionId?: string; goalId?: string | null };
// O6（2026-11-27）：续轮停止/暂停事件。`visibleLine` 由 Rust 侧 `GoalRoundStopReason::visible_line()`
// 唯一拼装（与 TUI 状态行同源），前端**不得**自行拼措辞。
type GoalRoundsStoppedEventPayload = {
  sessionId?: string;
  goalId?: string;
  reason?: string;
  visibleLine?: string;
  roundsStarted?: number;
  maxRounds?: number;
  consecutiveFailures?: number;
};

const GOAL_CHANGED_EVENT = "goal://changed";
const GOAL_ROUND_EVENT = "goal://round";
const GOAL_CLEARED_EVENT = "goal://cleared";
const GOAL_ROUNDS_STOPPED_EVENT = "goal://rounds_stopped";

function refreshGoal(): void {
  void refreshForTurn(props.sessionId);
}

// O6：最近一次续轮停止/暂停的可见原因（成功起一轮或目标变更后清空）。
const roundsStoppedLine = ref<string | null>(null);

// O7（2026-11-27）：双预算展示文案。真源在 Rust `goal::budget_summary_lines`（与 TUI
// `/goal show` 同源），前端只负责渲染，**不得**自行拼「8 轮 / 50 轮」措辞。
const budgetLines = ref<{ perInputLine: string; targetBudgetLine: string } | null>(null);

async function refreshBudgetLines(): Promise<void> {
  if (!isTauriAvailable()) return;
  try {
    const payload = await safeInvoke<{ perInputLine?: unknown; targetBudgetLine?: unknown } | null>(
      "goal_budget_lines",
      { sessionId: props.sessionId }
    );
    // 形状校验：无目标时后端回 null；调用被 mock/降级成别的载荷时宁可少渲染一行，
    // 也不要把 undefined 渲染成空 li（那会让「预算说明」看起来像故障）。
    budgetLines.value =
      payload && typeof payload.perInputLine === "string" && typeof payload.targetBudgetLine === "string"
        ? { perInputLine: payload.perInputLine, targetBudgetLine: payload.targetBudgetLine }
        : null;
  } catch (error) {
    // 展示面失败不阻断目标条：预算行缺席比整块报错更可用。
    console.warn("[goal] budget lines unavailable:", error);
    budgetLines.value = null;
  }
}

let unlistenHandlers: Array<() => void> = [];

onMounted(() => {
  refreshGoal();
  void refreshBudgetLines();
  void (async () => {
    try {
      unlistenHandlers.push(
        await safeListen<GoalChangedEventPayload>(GOAL_CHANGED_EVENT, ({ payload }) => {
          const eventSessionId = payload?.sessionId?.trim();
          if (eventSessionId && eventSessionId !== props.sessionId) {
            return;
          }
          roundsStoppedLine.value = null;
          refreshGoal();
        })
      );
      unlistenHandlers.push(
        await safeListen<GoalRoundEventPayload>(GOAL_ROUND_EVENT, () => {
          // 新的一轮已经起来 ⇒ 上一条「已暂停/已停止」不再成立。
          roundsStoppedLine.value = null;
          refreshGoal();
        })
      );
      unlistenHandlers.push(
        await safeListen<GoalRoundsStoppedEventPayload>(
          GOAL_ROUNDS_STOPPED_EVENT,
          ({ payload }) => {
            const eventSessionId = payload?.sessionId?.trim();
            if (eventSessionId && eventSessionId !== props.sessionId) {
              return;
            }
            roundsStoppedLine.value = payload?.visibleLine?.trim() || null;
            // 停止原因本身可能伴随相位变化（如预算耗尽落 blocked）⇒ 顺带刷新目标条。
            refreshGoal();
          }
        )
      );
      unlistenHandlers.push(
        await safeListen<GoalClearedEventPayload>(GOAL_CLEARED_EVENT, ({ payload }) => {
          const eventSessionId = payload?.sessionId?.trim();
          if (eventSessionId && eventSessionId !== props.sessionId) {
            return;
          }
          refreshGoal();
        })
      );
    } catch (error) {
      console.warn("[wave-1] goal event subscription failed:", error);
    }
  })();
});

onBeforeUnmount(() => {
  for (const unlisten of unlistenHandlers) {
    try {
      unlisten();
    } catch {
      // 卸载阶段忽略 unlisten 失败（不阻塞组件销毁）。
    }
  }
  unlistenHandlers = [];
});

watch(
  () => props.sessionId,
  () => {
    refreshGoal();
    void refreshBudgetLines();
  }
);

const phaseVariant = computed(() => {
  switch (currentGoal.value?.phase) {
    case "active":
      return "success";
    case "paused":
      return "warning";
    case "blocked":
      return "danger";
    case "completed":
      return "secondary";
    default:
      return "secondary";
  }
});

const phaseLabel = computed(() => {
  switch (currentGoal.value?.phase) {
    case "active":
      return "活跃中";
    case "paused":
      return "已暂停";
    case "blocked":
      return "已阻断";
    case "completed":
      return "已达成";
    default:
      return currentGoal.value?.phase || "无目标";
  }
});

async function handlePause() {
  await goalStore.pause(props.sessionId);
}

async function handleResume() {
  await goalStore.resume(props.sessionId);
}

async function handleComplete() {
  await goalStore.complete(props.sessionId);
}
</script>

<template>
  <section
    v-if="shouldRender"
    class="collapsible-shell border-b border-stone-200/60 pb-3"
    :data-open="isOpen"
    data-testid="goal-bar"
  >
    <button
      class="flex w-full items-center justify-between gap-3 text-left"
      type="button"
      data-testid="goal-panel-toggle"
      @click="emit('toggle')"
    >
      <div class="flex items-center gap-2 text-[11px] uppercase tracking-[0.18em] text-stone-500">
        <Target class="h-3.5 w-3.5 text-amber-500 dark:text-amber-400" />
        <span>目标</span>
      </div>
      <div class="flex items-center gap-2">
        <span v-if="currentGoal" class="text-[10px] leading-[1.2] text-stone-400">
          {{ currentGoal.roundsStarted }}/{{ currentGoal.maxGoalRounds }}
        </span>
        <Badge v-if="currentGoal" :variant="phaseVariant" class="shrink-0 text-[10px] px-1.5 py-0.2">
          {{ phaseLabel }}
        </Badge>
        <span v-else class="text-[10px] text-stone-400">无目标</span>
        <ChevronRight
          class="h-3.5 w-3.5 shrink-0 text-stone-300 transition duration-200"
          :class="{ 'rotate-90': isOpen }"
        />
      </div>
    </button>

    <div v-show="isOpen" class="mt-2">
      <div
        v-if="currentGoal"
        class="rounded-[0.55rem] border border-stone-200/80 bg-[#fbf8f3] px-3 py-2 space-y-2 dark:border-stone-800 dark:bg-stone-900/60"
      >
        <!-- 目标主体信息 -->
        <div class="space-y-1">
          <div
            class="text-xs font-semibold leading-snug text-stone-800 dark:text-stone-200 break-words"
            :title="currentGoal.objective"
          >
            {{ currentGoal.objective }}
          </div>
          <div class="text-[10px] text-stone-400">
            轮次: {{ currentGoal.roundsStarted }} / {{ currentGoal.maxGoalRounds }}
          </div>
          <!-- O7：双预算分别展示（文案真源在 Rust `goal::budget_summary_lines`）。 -->
          <div
            v-if="budgetLines"
            class="text-[10px] leading-snug text-stone-400"
            data-testid="goal-budget-lines"
          >
            <div>{{ budgetLines.perInputLine }}</div>
            <div>{{ budgetLines.targetBudgetLine }}</div>
          </div>
          <!-- O6：续轮停止/暂停的可见原因（文案真源在 Rust `GoalRoundStopReason::visible_line()`）。 -->
          <div
            v-if="roundsStoppedLine"
            class="text-[10px] leading-snug text-amber-600 dark:text-amber-400"
            data-testid="goal-rounds-stopped"
          >
            {{ roundsStoppedLine }}
          </div>
        </div>

        <!-- 控制动作按钮组 -->
        <div class="flex items-center gap-1.5 pt-0.5 border-t border-stone-200/40 dark:border-stone-800/40">
          <Button
            v-if="isActive"
            size="sm"
            variant="outline"
            class="h-6 gap-1 px-2 text-[11px]"
            :disabled="updating"
            @click="handlePause"
          >
            <LoaderCircle v-if="updating" class="h-3 w-3 animate-spin" />
            <Pause v-else class="h-3 w-3 text-stone-500" />
            暂停
          </Button>

          <Button
            v-if="isPaused || isBlocked"
            size="sm"
            variant="outline"
            class="h-6 gap-1 px-2 text-[11px]"
            :disabled="updating"
            @click="handleResume"
          >
            <LoaderCircle v-if="updating" class="h-3 w-3 animate-spin" />
            <Play v-else class="h-3 w-3 text-emerald-600 dark:text-emerald-400" />
            继续
          </Button>

          <Button
            v-if="!isCompleted"
            size="sm"
            variant="outline"
            class="h-6 gap-1 px-2 text-[11px]"
            :disabled="updating"
            @click="handleComplete"
          >
            <CheckCircle2 class="h-3 w-3 text-stone-500" />
            达成
          </Button>
        </div>

        <!-- 阻断信息提示条 -->
        <div
          v-if="isBlocked && currentGoal.blocked_reason"
          class="flex items-center gap-1.5 rounded bg-red-50 px-2 py-1 text-[11px] text-red-700 dark:bg-red-950/40 dark:text-red-300"
          data-testid="goal-blocked-banner"
        >
          <AlertCircle class="h-3.5 w-3.5 shrink-0 text-red-500" />
          <span class="break-words leading-snug">阻断原因：{{ currentGoal.blocked_reason }}</span>
        </div>
      </div>

      <!-- 空态引导 -->
      <div
        v-else
        class="rounded-[0.55rem] border border-dashed border-stone-200/80 bg-stone-50/50 p-2.5 text-center text-[11px] text-stone-400 dark:border-stone-800 dark:bg-stone-900/30"
      >
        <span>当前会话暂无目标</span>
        <div class="mt-1 text-[10px] text-stone-400/80">
          可通过 <code class="rounded bg-stone-200/60 px-1 py-0.5 text-stone-600 dark:bg-stone-800 dark:text-stone-300">/goal &lt;目标&gt;</code> 创建
        </div>
      </div>
    </div>
  </section>
</template>

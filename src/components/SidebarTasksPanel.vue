<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, watch } from "vue";
import { storeToRefs } from "pinia";
import {
  AlertCircle,
  Check,
  ChevronRight,
  Circle,
  ListChecks,
  LoaderCircle,
  Play,
  RotateCcw,
  ShieldCheck,
} from "lucide-vue-next";
import { usePlanStore } from "@/stores/plan";
import { useTeamStore } from "@/stores/team";
import { useAskStore } from "@/stores/ask";
import { planReviewOf } from "@/lib/plan-review";
import MarkdownRenderer from "@/components/MarkdownRenderer.vue";
import Button from "@/components/ui/Button.vue";
import Badge from "@/components/ui/Badge.vue";
import type { PendingAsk, PlanReviewIntent } from "@/types/ask-plan";

const props = defineProps<{
  sessionId: string;
  open: boolean;
}>();

const emit = defineEmits<{ toggle: [] }>();

const planStore = usePlanStore();
const teamStore = useTeamStore();
const askStore = useAskStore();

const { mode, todos, loading, todosLoading, error, todoProgress } = storeToRefs(planStore);
const { sortedTasks: teamTasks } = storeToRefs(teamStore);

const reviewing = ref(false);

const completedSessionCount = computed(() => todoProgress.value.completed);
const completedTeamCount = computed(
  () => teamTasks.value.filter((task) => task.status === "completed").length
);

const totalTasksCount = computed(() => todos.value.length + teamTasks.value.length);
const totalCompletedCount = computed(
  () => completedSessionCount.value + completedTeamCount.value
);

const taskSummaryBadge = computed(() =>
  totalTasksCount.value > 0
    ? `${totalCompletedCount.value}/${totalTasksCount.value}`
    : ""
);

const planBody = computed(() => (mode.value.plan ?? "").trim());

const showPlanBar = computed(() => mode.value.active || Boolean(planBody.value));

const modeLabel = computed(() => {
  if (mode.value.planApproved) return "已批准 · 只读回看";
  if (mode.value.active) return "规划中 · 写/执行锁定";
  return "未激活";
});

const modeVariant = computed<"secondary" | "warning" | "success">(() => {
  if (mode.value.planApproved) return "success";
  if (mode.value.active) return "warning";
  return "secondary";
});

const matchingPlanReview = computed<{ ask: PendingAsk; review: PlanReviewIntent } | null>(() => {
  const sid = props.sessionId?.trim();
  if (!sid) return null;
  for (const ask of askStore.pendingAsks) {
    if (ask.sessionId !== sid) continue;
    const review = planReviewOf(ask);
    if (review) {
      return { ask, review };
    }
  }
  return null;
});

const panelError = computed(() => error.value || askStore.error);

const isEmpty = computed(
  () =>
    !showPlanBar.value &&
    todos.value.length === 0 &&
    teamTasks.value.length === 0
);

async function refresh() {
  if (!props.sessionId) return;
  await Promise.allSettled([
    planStore.fetchMode(props.sessionId),
    planStore.listTodos(props.sessionId),
  ]);
}

async function approvePlan() {
  if (!props.sessionId || reviewing.value) return;
  reviewing.value = true;
  try {
    const matched = matchingPlanReview.value;
    if (matched) {
      await askStore.answer(matched.ask, { answer: matched.review.approveLabel });
    } else {
      await planStore.reviewPlan(props.sessionId, true);
    }
  } finally {
    reviewing.value = false;
  }
}

async function keepPlanning() {
  if (!props.sessionId || reviewing.value) return;
  reviewing.value = true;
  try {
    const matched = matchingPlanReview.value;
    if (matched) {
      await askStore.answer(matched.ask, {
        answer: matched.review.keepPlanningLabel || "继续规划",
        approved: false,
      });
    } else {
      await planStore.reviewPlan(props.sessionId, false);
    }
  } finally {
    reviewing.value = false;
  }
}

let unlistenTodoChanged: (() => void) | null = null;

onMounted(() => {
  void refresh();
  unlistenTodoChanged = planStore.subscribeTodoChanged(() => props.sessionId);
});

onUnmounted(() => {
  if (unlistenTodoChanged) {
    unlistenTodoChanged();
    unlistenTodoChanged = null;
  }
});

watch(
  () => props.sessionId,
  () => {
    void refresh();
  }
);

watch(
  () => props.open,
  (isOpen) => {
    if (isOpen) void refresh();
  }
);
</script>

<template>
  <section class="collapsible-shell" :data-open="open" data-testid="sidebar-tasks-section">
    <button
      class="flex w-full items-center justify-between gap-3 text-left"
      type="button"
      data-testid="sidebar-tasks-toggle"
      @click="emit('toggle')"
    >
      <div class="flex items-center gap-2 text-[11px] uppercase tracking-[0.18em] text-stone-500">
        <ListChecks class="h-3.5 w-3.5" />
        <span>任务</span>
      </div>
      <div class="flex items-center gap-2">
        <span
          v-if="taskSummaryBadge"
          class="tabular-nums text-[10px] leading-[1.2] text-stone-400"
          data-testid="sidebar-tasks-progress"
        >
          {{ taskSummaryBadge }}
        </span>
        <ChevronRight
          class="h-3.5 w-3.5 shrink-0 text-stone-300 transition duration-200"
          :class="{ 'rotate-90': open }"
        />
      </div>
    </button>

    <div class="collapsible-body">
      <div class="collapsible-content mt-2 space-y-3">
        <div
          v-if="panelError"
          class="flex items-start gap-1.5 text-[11px] leading-4 text-rose-700"
          data-testid="sidebar-tasks-error"
        >
          <AlertCircle class="mt-0.5 h-3.5 w-3.5 shrink-0 text-rose-500" />
          <span>{{ panelError }}</span>
        </div>

        <!-- 轻量 Plan 模式状态条（无卡片外框） -->
        <div v-if="showPlanBar" class="space-y-1.5" data-testid="sidebar-plan-status">
          <div class="flex flex-wrap items-center justify-between gap-1.5">
            <div class="flex min-w-0 items-center gap-1.5">
              <ShieldCheck class="h-3 w-3 shrink-0 text-stone-500" />
              <span class="truncate text-[11px] font-medium text-stone-700">Plan 模式</span>
              <Badge :variant="modeVariant">{{ modeLabel }}</Badge>
            </div>
          </div>

          <div
            v-if="planBody"
            class="max-h-40 overflow-y-auto px-0.5 text-[11px] leading-4 text-stone-600"
            data-testid="sidebar-plan-body"
          >
            <MarkdownRenderer :content="planBody" />
          </div>

          <div
            v-if="mode.active && planBody && !mode.planApproved"
            class="flex items-center gap-1.5 pt-0.5"
            data-testid="sidebar-plan-review-actions"
          >
            <Button
              size="sm"
              variant="outline"
              class="h-5 px-1.5 text-[10px] text-emerald-700 border-emerald-300 hover:bg-emerald-50"
              :disabled="reviewing"
              data-testid="sidebar-plan-approve"
              @click="approvePlan"
            >
              <LoaderCircle v-if="reviewing" class="mr-1 h-2.5 w-2.5 animate-spin" />
              <Play v-else class="mr-1 h-2.5 w-2.5 fill-current" />
              批准执行
            </Button>
            <Button
              size="sm"
              variant="ghost"
              class="h-5 px-1.5 text-[10px] text-amber-800 hover:bg-amber-50"
              :disabled="reviewing"
              data-testid="sidebar-plan-keep-planning"
              @click="keepPlanning"
            >
              <RotateCcw class="mr-1 h-2.5 w-2.5" />
              继续规划
            </Button>
          </div>
        </div>

        <!-- 会话任务（无卡片、无划线） -->
        <div v-if="todos.length > 0" class="space-y-1.5" data-testid="sidebar-session-tasks">
          <div class="flex items-center justify-between text-[10px] text-stone-400">
            <span>会话</span>
            <span class="tabular-nums">{{ completedSessionCount }}/{{ todos.length }}</span>
          </div>
          <ul class="space-y-1.5">
            <li
              v-for="(todo, index) in todos"
              :key="index"
              class="flex items-center gap-1.5 text-[11px] leading-4"
            >
              <Check
                v-if="todo.status === 'completed'"
                class="h-3.5 w-3.5 shrink-0 text-emerald-600/85"
              />
              <LoaderCircle
                v-else-if="todo.status === 'in_progress'"
                class="h-3.5 w-3.5 shrink-0 animate-spin text-amber-600"
              />
              <Circle v-else class="h-3.5 w-3.5 shrink-0 text-stone-300" />
              <span
                class="min-w-0 flex-1 truncate"
                :class="todo.status === 'completed' ? 'text-stone-500' : 'text-stone-700'"
              >
                {{ todo.content }}
              </span>
            </li>
          </ul>
        </div>

        <!-- 团队任务（无卡片、无划线、轻量负责人徽章） -->
        <div v-if="teamTasks.length > 0" class="space-y-1.5" data-testid="sidebar-team-tasks">
          <div class="flex items-center justify-between text-[10px] text-stone-400">
            <span>团队</span>
            <span class="tabular-nums">{{ completedTeamCount }}/{{ teamTasks.length }}</span>
          </div>
          <ul class="space-y-1.5">
            <li
              v-for="task in teamTasks"
              :key="task.task_id"
              class="flex items-center gap-1.5 text-[11px] leading-4"
            >
              <Check
                v-if="task.status === 'completed'"
                class="h-3.5 w-3.5 shrink-0 text-emerald-600/85"
              />
              <LoaderCircle
                v-else-if="task.status === 'in_progress'"
                class="h-3.5 w-3.5 shrink-0 animate-spin text-amber-600"
              />
              <Circle v-else class="h-3.5 w-3.5 shrink-0 text-stone-300" />
              <span
                class="min-w-0 flex-1 truncate"
                :class="task.status === 'completed' ? 'text-stone-500' : 'text-stone-700'"
              >
                {{ task.subject }}
              </span>
              <span
                v-if="task.owner"
                data-testid="task-owner-badge"
                class="shrink-0 rounded bg-stone-900/[0.055] px-1.5 py-0.5 text-[10px] leading-none text-stone-500"
              >
                {{ task.owner }}
              </span>
            </li>
          </ul>
        </div>

        <!-- 空态与加载态 -->
        <div
          v-if="isEmpty && (loading || todosLoading)"
          class="flex items-center gap-1.5 text-[11px] text-stone-400"
        >
          <LoaderCircle class="h-3 w-3 animate-spin" />
          <span>正在加载…</span>
        </div>
        <div
          v-else-if="isEmpty"
          class="text-[11px] text-stone-400"
          data-testid="sidebar-tasks-empty"
        >
          暂无任务
        </div>
      </div>
    </div>
  </section>
</template>

<style scoped>
.collapsible-shell > .collapsible-body {
  display: grid;
  grid-template-rows: 0fr;
  min-height: 0;
  opacity: 0;
  overflow: hidden;
  transition:
    grid-template-rows 260ms cubic-bezier(0.2, 0.72, 0.18, 1),
    opacity 180ms ease;
}

.collapsible-shell[data-open="true"] > .collapsible-body {
  grid-template-rows: 1fr;
  min-height: 0;
  opacity: 1;
}

.collapsible-content {
  min-height: 0;
  overflow: hidden;
}
</style>

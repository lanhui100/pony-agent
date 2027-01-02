<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { storeToRefs } from "pinia";
import {
  AlertTriangle,
  Check,
  CheckCircle2,
  Circle,
  ChevronRight,
  ListChecks,
  LoaderCircle,
  Maximize2,
  Play,
  RotateCcw,
  ShieldCheck,
  X
} from "lucide-vue-next";
import { usePlanStore } from "@/stores/plan";
import { useAskStore } from "@/stores/ask";
import { isImeComposingEvent } from "@/lib/ime";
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
const askStore = useAskStore();
const { mode, todos, loading, todosLoading, error, todoProgress } = storeToRefs(planStore);

const reviewing = ref(false);
const fullViewOpen = ref(false);
const showFeedbackInput = ref(false);
const feedbackText = ref("");

/**
 * 折叠头角标：**只显示待办任务的 x/x 进度**。
 *
 * Plan 已收敛为会话级协作模式（不是任务清单），任务进度只来自 Todo。
 */
const taskBadge = computed(() =>
  todoProgress.value.total > 0
    ? todoProgress.value.completed + "/" + todoProgress.value.total
    : ""
);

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

const planBody = computed(() => (mode.value.plan ?? "").trim());

const planTitle = computed(() => {
  const firstHeading = planBody.value
    .split("\n")
    .map((line) => line.trim())
    .find((line) => /^#{1,6}\s+\S/.test(line));
  return firstHeading ? firstHeading.replace(/^#{1,6}\s+/, "").trim() : "实施方案";
});

/** 与 WorkspaceComposer 共用 `planReviewOf` 严格收窄口径（含 `requestKind === "interaction"`）。 */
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

const todoSummary = computed(() => {
  const { completed, inProgress, pending, total } = todoProgress.value;
  if (total === 0) return "暂无任务";
  const parts = [completed + "/" + total + " 已完成"];
  if (inProgress > 0) parts.push(inProgress + " 进行中");
  if (pending > 0) parts.push(pending + " 待处理");
  return parts.join(" · ");
});

async function refresh() {
  if (!props.sessionId) return;
  await Promise.allSettled([
    planStore.fetchMode(props.sessionId),
    planStore.listTodos(props.sessionId)
  ]);
}

async function toggleMode() {
  if (!props.sessionId) return;
  await planStore.setMode(props.sessionId, !mode.value.active);
}

async function approvePlan() {
  if (!props.sessionId || reviewing.value) return;
  reviewing.value = true;
  try {
    const matched = matchingPlanReview.value;
    if (matched) {
      const res = await askStore.answer(matched.ask, { answer: matched.review.approveLabel });
      if (res !== null) {
        showFeedbackInput.value = false;
        feedbackText.value = "";
      }
    } else {
      await planStore.reviewPlan(props.sessionId, true);
      if (!planStore.error) {
        showFeedbackInput.value = false;
        feedbackText.value = "";
      }
    }
  } finally {
    reviewing.value = false;
  }
}

async function requestChanges() {
  if (!props.sessionId || reviewing.value) return;
  if (!matchingPlanReview.value) {
    await submitChanges();
    return;
  }
  if (!showFeedbackInput.value) {
    showFeedbackInput.value = true;
    return;
  }
  await submitChanges();
}

async function submitChanges() {
  if (!props.sessionId || reviewing.value) return;
  reviewing.value = true;
  try {
    const trimmed = feedbackText.value.trim();
    const matched = matchingPlanReview.value;
    if (matched) {
      const res = await askStore.answer(matched.ask, {
        answer: matched.review.keepPlanningLabel || "继续规划",
        approved: false,
        ...(trimmed ? { feedback: trimmed } : {})
      });
      if (res !== null) {
        showFeedbackInput.value = false;
        feedbackText.value = "";
      }
    } else {
      await planStore.reviewPlan(props.sessionId, false);
      if (!planStore.error) {
        showFeedbackInput.value = false;
        feedbackText.value = "";
      }
    }
  } finally {
    reviewing.value = false;
  }
}

function handleFeedbackEnter(event: KeyboardEvent) {
  if (isImeComposingEvent(event)) return;
  event.preventDefault();
  void submitChanges();
}

function handleModalKeydown(event: KeyboardEvent) {
  if (event.key === "Escape" && fullViewOpen.value && planBody.value) {
    event.preventDefault();
    fullViewOpen.value = false;
  }
}

watch(planBody, (body) => {
  if (!body) {
    fullViewOpen.value = false;
  }
});

watch(fullViewOpen, (isOpen) => {
  if (typeof window === "undefined") return;
  if (isOpen) {
    window.addEventListener("keydown", handleModalKeydown);
  } else {
    window.removeEventListener("keydown", handleModalKeydown);
  }
});

onBeforeUnmount(() => {
  if (typeof window !== "undefined") {
    window.removeEventListener("keydown", handleModalKeydown);
  }
});

onMounted(refresh);
watch(
  () => props.sessionId,
  () => {
    fullViewOpen.value = false;
    showFeedbackInput.value = false;
    feedbackText.value = "";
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
  <section class="collapsible-shell border-b border-stone-200/60 pb-4" :data-open="open">
    <button
      class="flex w-full items-center justify-between gap-3 text-left"
      type="button"
      data-testid="plan-panel-toggle"
      @click="emit('toggle')"
    >
      <div class="flex items-center gap-2 text-[11px] uppercase tracking-[0.18em] text-stone-500">
        <ListChecks class="h-3.5 w-3.5" />
        <span>计划与任务</span>
      </div>
      <div class="flex items-center gap-2">
        <span
          v-if="taskBadge"
          class="text-[10px] leading-[1.2] text-stone-400"
          data-testid="plan-panel-task-progress"
        >
          {{ taskBadge }}
        </span>
        <ChevronRight
          class="h-3.5 w-3.5 shrink-0 text-stone-300 transition duration-200"
          :class="{ 'rotate-90': open }"
        />
      </div>
    </button>

    <div class="collapsible-body">
      <div class="collapsible-content mt-2 space-y-2">
        <div v-if="panelError" class="flex items-start gap-1.5 text-[11px] leading-4 text-rose-700">
          <AlertTriangle class="mt-0.5 h-3 w-3 shrink-0 text-rose-500" />
          <span>{{ panelError }}</span>
        </div>

        <!-- Plan 模式：状态 + Markdown 可滚动正文 + 查看全文 + 审批联动 -->
        <div
          class="rounded-[0.55rem] border border-stone-200/80 bg-[#fbf8f3] px-3 py-2"
          data-testid="plan-mode-card"
        >
          <div class="flex items-center justify-between gap-2">
            <div class="flex min-w-0 items-center gap-1.5">
              <ShieldCheck class="h-3 w-3 shrink-0 text-stone-500" />
              <span class="truncate text-[12px] font-medium text-stone-800">Plan 模式</span>
              <Badge :variant="modeVariant">{{ modeLabel }}</Badge>
            </div>
            <div class="flex shrink-0 items-center gap-1">
              <button
                v-if="planBody"
                type="button"
                data-testid="plan-panel-expand"
                class="inline-flex h-5 items-center gap-0.5 rounded px-1.5 text-[10px] text-amber-800 transition hover:bg-amber-100/80"
                title="查看完整方案"
                @click="fullViewOpen = true"
              >
                <Maximize2 class="h-2.5 w-2.5" />
                全文
              </button>
              <Button
                size="sm"
                variant="outline"
                class="h-5 shrink-0 px-1.5 text-[10px]"
                data-testid="plan-mode-toggle"
                @click="toggleMode"
              >
                {{ mode.active ? "退出" : "进入" }}
              </Button>
            </div>
          </div>

          <div
            v-if="planBody"
            class="scrollbar-compact mt-2 max-h-48 overflow-y-auto rounded-md border border-stone-200/70 bg-white/85 px-2.5 py-1.5 text-[11px] leading-4 text-stone-700"
            data-testid="plan-mode-body"
          >
            <MarkdownRenderer :content="planBody" />
          </div>
          <div v-else class="mt-1 px-0.5 text-[10px] leading-5 text-stone-400">
            模型尚未提交方案（ExitPlanMode 后出现在这里）
          </div>

          <!-- 修改意见输入框（仅点击「继续规划/要求修改」时展开） -->
          <div
            v-if="showFeedbackInput && mode.active && planBody && !mode.planApproved"
            class="mt-2"
            data-testid="plan-panel-feedback-box"
          >
            <textarea
              v-model="feedbackText"
              data-testid="plan-panel-feedback-input"
              rows="2"
              :disabled="reviewing"
              placeholder="输入修改意见（可留空），Enter 发送…"
              class="scrollbar-compact w-full resize-none rounded-md border border-amber-300/80 bg-white px-2 py-1.5 text-[11px] leading-4 text-stone-800 placeholder:text-stone-400 outline-none focus:border-amber-500 disabled:opacity-50"
              @keydown.enter.exact="handleFeedbackEnter"
            />
          </div>

          <!-- 方案审批：批准执行 / 要求修改（优先复用待决 Ask 通道） -->
          <div
            v-if="mode.active && planBody && !mode.planApproved"
            class="mt-2 flex items-center gap-1.5"
            data-testid="plan-review-actions"
          >
            <Button
              size="sm"
              variant="outline"
              class="h-5 px-1.5 text-[10px] text-emerald-700 border-emerald-300 hover:bg-emerald-50"
              :disabled="reviewing"
              data-testid="plan-approve-execution"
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
              data-testid="plan-keep-planning"
              @click="requestChanges"
            >
              <RotateCcw class="mr-1 h-2.5 w-2.5" />
              {{ matchingPlanReview ? (showFeedbackInput ? "发送意见" : "要求修改") : "继续规划" }}
            </Button>
          </div>
        </div>

        <!-- 任务（Todo）：独立 x/x 进度 -->
        <div class="rounded-[0.55rem] border border-stone-200/80 px-3 py-2">
          <div class="flex items-center justify-between gap-2">
            <span class="text-[12px] font-medium text-stone-800">任务</span>
            <span class="text-[10px] leading-[1.2] text-stone-400" data-testid="plan-todo-progress">
              {{ todoSummary }}
            </span>
          </div>

          <div
            v-if="loading && todos.length === 0"
            class="mt-1 flex items-center gap-1.5 text-[10px] leading-5 text-stone-400"
          >
            <LoaderCircle class="h-3 w-3 animate-spin" />
            正在加载…
          </div>
          <div
            v-else-if="todos.length === 0 && !todosLoading"
            class="mt-1 text-[10px] leading-5 text-stone-400"
          >
            暂无任务
          </div>
          <ul v-else class="mt-1 space-y-0.5" data-testid="plan-todos">
            <li
              v-for="(todo, index) in todos"
              :key="index"
              class="flex items-start gap-1.5 text-[11px] leading-4"
            >
              <CheckCircle2
                v-if="todo.status === 'completed'"
                class="mt-0.5 h-3 w-3 shrink-0 text-emerald-600"
              />
              <Circle v-else-if="todo.status === 'pending'" class="mt-0.5 h-3 w-3 shrink-0 text-stone-300" />
              <Check v-else class="mt-0.5 h-3 w-3 shrink-0 text-amber-600" />
              <span
                class="min-w-0 break-words"
                :class="todo.status === 'completed' ? 'text-stone-400 line-through' : 'text-stone-600'"
              >
                {{ todo.content }}
              </span>
            </li>
          </ul>
        </div>
      </div>
    </div>

    <!-- 方案全文只读模态窗（支持审批前审阅与批准后只读回看） -->
    <Teleport to="body">
      <div
        v-if="fullViewOpen && planBody"
        data-testid="plan-panel-fullscreen-modal"
        class="fixed inset-0 z-50 flex items-center justify-center bg-stone-900/45 p-4 backdrop-blur-[1px]"
        @click.self="fullViewOpen = false"
      >
        <div class="flex max-h-[85vh] w-full max-w-3xl flex-col rounded-2xl border border-stone-200 bg-white shadow-xl">
          <div class="flex items-center justify-between border-b border-stone-200 px-4 py-3">
            <div class="flex min-w-0 items-center gap-2">
              <ShieldCheck class="h-4 w-4 shrink-0 text-amber-600" />
              <h3 class="truncate text-[14px] font-semibold text-stone-800">{{ planTitle }}</h3>
              <Badge :variant="modeVariant">{{ modeLabel }}</Badge>
            </div>
            <button
              type="button"
              class="rounded-md p-1 text-stone-400 transition hover:bg-stone-100 hover:text-stone-700"
              aria-label="关闭全文预览"
              @click="fullViewOpen = false"
            >
              <X class="h-4 w-4" />
            </button>
          </div>
          <div class="overflow-y-auto px-5 py-4 text-[13px] leading-relaxed text-stone-700">
            <MarkdownRenderer :content="planBody" />
          </div>
          <div class="flex items-center justify-end gap-2 border-t border-stone-200 px-4 py-2.5">
            <Button size="sm" variant="outline" @click="fullViewOpen = false">
              关闭
            </Button>
          </div>
        </div>
      </div>
    </Teleport>
  </section>
</template>

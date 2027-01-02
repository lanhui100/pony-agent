<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from "vue";
import { isImeComposingEvent } from "@/lib/ime";
import {
  Check,
  LoaderCircle,
  Maximize2,
  MessageSquare,
  RotateCcw,
  ShieldCheck,
  X
} from "lucide-vue-next";
import MarkdownRenderer from "@/components/MarkdownRenderer.vue";
import Button from "@/components/ui/Button.vue";
import type { PendingAsk, PlanReviewIntent } from "@/types/ask-plan";

const props = defineProps<{
  ask: PendingAsk;
  review: PlanReviewIntent;
  busy: boolean;
  cancelling: boolean;
  answering: boolean;
  error?: string | null;
}>();

const emit = defineEmits<{
  approve: [label: string];
  keepPlanning: [payload: { answer: string; approved: false; feedback?: string }];
  dismiss: [];
}>();

const showFeedbackInput = ref(false);
const feedbackText = ref("");
const fullViewOpen = ref(false);

const keepPlanningLabel = computed(
  () => props.review.keepPlanningLabel?.trim() || "继续规划"
);

const planTitle = computed(() => {
  const firstHeading = props.review.plan
    .split("\n")
    .map((line) => line.trim())
    .find((line) => /^#{1,6}\s+\S/.test(line));
  return firstHeading ? firstHeading.replace(/^#{1,6}\s+/, "").trim() : "待审实施计划";
});

watch(
  () => props.ask.requestId,
  () => {
    showFeedbackInput.value = false;
    feedbackText.value = "";
    fullViewOpen.value = false;
  }
);

function handleApprove() {
  if (props.busy) return;
  emit("approve", props.review.approveLabel);
}

function handleRequestChanges() {
  if (props.busy) return;
  if (!showFeedbackInput.value) {
    showFeedbackInput.value = true;
    return;
  }
  submitFeedback();
}

function handleFeedbackEnter(event: KeyboardEvent) {
  if (isImeComposingEvent(event)) return;
  event.preventDefault();
  submitFeedback();
}

function submitFeedback() {
  if (props.busy) return;
  const trimmed = feedbackText.value.trim();
  emit("keepPlanning", {
    answer: keepPlanningLabel.value,
    approved: false,
    ...(trimmed ? { feedback: trimmed } : {})
  });
}

function handleModalKeydown(event: KeyboardEvent) {
  if (event.key === "Escape" && fullViewOpen.value) {
    event.preventDefault();
    fullViewOpen.value = false;
  }
}

watch(fullViewOpen, (open) => {
  if (typeof window === "undefined") return;
  if (open) {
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

function handleDismiss() {
  if (props.busy) return;
  emit("dismiss");
}
</script>

<template>
  <div
    data-testid="plan-review-panel"
    class="flex flex-col rounded-xl border border-amber-300/70 bg-amber-50/40 p-3"
    role="region"
    :aria-label="ask.prompt || '方案审阅'"
  >
    <!-- 顶部琥珀色决策条带 -->
    <div class="flex items-center justify-between gap-2 border-b border-amber-200/70 pb-2">
      <div class="flex min-w-0 items-center gap-2">
        <span
          class="inline-flex shrink-0 items-center gap-1 rounded-full bg-amber-500/15 px-2 py-0.5 text-[11px] font-semibold text-amber-900"
        >
          <ShieldCheck class="h-3 w-3" />
          方案审阅
        </span>
        <span class="truncate text-[13px] font-semibold text-stone-800">
          {{ planTitle }}
        </span>
      </div>
      <button
        type="button"
        data-testid="plan-review-expand"
        class="inline-flex shrink-0 items-center gap-1 rounded-md px-2 py-0.5 text-[11px] text-amber-800 transition hover:bg-amber-100/80"
        @click="fullViewOpen = true"
      >
        <Maximize2 class="h-3 w-3" />
        查看全文
      </button>
    </div>

    <!-- 可滚动 Markdown 方案正文 -->
    <div
      data-testid="plan-review-body"
      class="scrollbar-compact mt-2 max-h-56 overflow-y-auto rounded-lg border border-stone-200/70 bg-white/90 px-3 py-2 text-[12px] leading-relaxed text-stone-700"
    >
      <MarkdownRenderer :content="review.plan" />
    </div>

    <!-- 修改意见输入区（点击「要求修改」后展开） -->
    <div v-if="showFeedbackInput" class="mt-2.5 space-y-1.5" data-testid="plan-review-feedback-box">
      <textarea
        v-model="feedbackText"
        data-testid="plan-review-feedback-input"
        rows="2"
        :disabled="busy"
        placeholder="输入修改意见（可留空直接要求继续规划），Enter 提交，Shift+Enter 换行…"
        class="scrollbar-compact w-full resize-none rounded-lg border border-amber-300/80 bg-white px-2.5 py-2 text-[12px] leading-5 text-stone-800 placeholder:text-stone-400 outline-none focus:border-amber-500 disabled:opacity-50"
        @keydown.enter.exact="handleFeedbackEnter"
      />
    </div>

    <!-- 底部三路操作行：先聊几句 / 要求修改 / 同意执行 -->
    <div class="mt-3 flex flex-wrap items-center justify-between gap-2">
      <div class="flex min-w-0 items-center gap-2">
        <button
          type="button"
          data-testid="plan-review-dismiss"
          :disabled="busy"
          class="inline-flex items-center gap-1 rounded-md px-2 py-1 text-[12px] text-stone-500 transition hover:bg-stone-200/60 hover:text-stone-700 disabled:opacity-40"
          @click="handleDismiss"
        >
          <LoaderCircle v-if="cancelling" class="h-3 w-3 animate-spin" />
          <MessageSquare v-else class="h-3 w-3" />
          先聊几句
        </button>
        <span v-if="error" class="truncate text-[11px] text-rose-600">{{ error }}</span>
      </div>

      <div class="flex items-center gap-2">
        <Button
          size="sm"
          variant="outline"
          data-testid="plan-review-request-changes"
          :disabled="busy"
          class="h-7 border-amber-300 bg-white px-2.5 text-[12px] text-amber-800 hover:bg-amber-50"
          @click="handleRequestChanges"
        >
          <RotateCcw class="mr-1 h-3 w-3" />
          {{ showFeedbackInput ? "发送修改意见" : "要求修改" }}
        </Button>
        <Button
          size="sm"
          data-testid="plan-review-approve"
          :disabled="busy"
          class="h-7 bg-emerald-600 px-3 text-[12px] text-white hover:bg-emerald-700"
          @click="handleApprove"
        >
          <LoaderCircle v-if="answering" class="mr-1 h-3 w-3 animate-spin" />
          <Check v-else class="mr-1 h-3 w-3" />
          {{ review.approveLabel }}
        </Button>
      </div>
    </div>

    <!-- 全文只读阅读模态窗 -->
    <Teleport to="body">
      <div
        v-if="fullViewOpen"
        data-testid="plan-review-fullscreen-modal"
        class="fixed inset-0 z-50 flex items-center justify-center bg-stone-900/45 p-4 backdrop-blur-[1px]"
        @click.self="fullViewOpen = false"
      >
        <div class="flex max-h-[85vh] w-full max-w-3xl flex-col rounded-2xl border border-stone-200 bg-white shadow-xl">
          <div class="flex items-center justify-between border-b border-stone-200 px-4 py-3">
            <div class="flex items-center gap-2">
              <ShieldCheck class="h-4 w-4 text-amber-600" />
              <h3 class="text-[14px] font-semibold text-stone-800">{{ planTitle }}</h3>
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
            <MarkdownRenderer :content="review.plan" />
          </div>
          <div class="flex items-center justify-end gap-2 border-t border-stone-200 px-4 py-2.5">
            <Button size="sm" variant="outline" @click="fullViewOpen = false">
              返回审阅
            </Button>
          </div>
        </div>
      </div>
    </Teleport>
  </div>
</template>

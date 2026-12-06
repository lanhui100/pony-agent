<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import {
  AlertCircle,
  ArrowDownToLine,
  Check,
  ChevronDown,
  ChevronUp,
  Copy,
  Maximize2,
  Minimize2,
  RefreshCw,
  Square,
  Terminal,
  WrapText,
  X,
} from "lucide-vue-next";
import {
  countOutputLines,
  formatJobElapsed,
  formatJobStatusZh,
  sanitizeJobOutput,
} from "@/lib/jobOutputSanitizer";
import { isTauriAvailable } from "@/lib/tauri";
import { isJobStatusFailed, isJobStatusRunning, useJobsStore } from "@/stores/jobs";
import type { BackgroundJobItem } from "@/types/jobs";

const props = defineProps<{
  sessionId: string | null;
  job: BackgroundJobItem | null;
  onKill?: (jobId: string) => Promise<boolean>;
}>();

const emit = defineEmits<{
  close: [];
}>();

const MAX_OUTPUT_CHARS = 2 * 1024 * 1024;
const POLL_INTERVAL_MS = 1_500;
const NEAR_BOTTOM_THRESHOLD_PX = 28;

const jobsStore = useJobsStore();
const loading = ref(false);
const killing = ref(false);
const errorMessage = ref<string | null>(null);
const outputText = ref("");
const cursor = ref(0);
const liveStatus = ref<string>("");
const exitCode = ref<number | null>(null);
const truncated = ref(false);
const outputPreRef = ref<HTMLElement | null>(null);

// 阅读体验状态
const followTail = ref(true);
const wrapLines = ref(true);
const wideMode = ref(false);
const commandExpanded = ref(false);
const copiedTarget = ref<"output" | "command" | null>(null);
const nowSec = ref(Math.floor(Date.now() / 1000));

let pollTimer: ReturnType<typeof setInterval> | null = null;
let clockTimer: ReturnType<typeof setInterval> | null = null;
let copyResetTimer: ReturnType<typeof setTimeout> | null = null;
let programmaticScrollGuard = false;
let programmaticScrollRaf: number | null = null;
let isMounted = true;
let requestSeq = 0;

// 抽屉关闭时（!props.job）返回空串，确保 isRunning 为 false，打开运行中任务时必定触发 clockTimer。
const effectiveStatus = computed(() =>
  props.job ? liveStatus.value || props.job.status || "running" : ""
);
const isRunning = computed(() => Boolean(props.job) && isJobStatusRunning(effectiveStatus.value));
const isFailed = computed(() => Boolean(props.job) && isJobStatusFailed(effectiveStatus.value));
const statusLabel = computed(() => formatJobStatusZh(effectiveStatus.value));
const elapsedText = computed(() =>
  isRunning.value ? formatJobElapsed(props.job?.started_at, nowSec.value) : ""
);

const titleText = computed(() => {
  const desc = props.job?.description?.trim();
  if (desc) return desc;
  const cmd = props.job?.command?.replace(/\s+/g, " ").trim() ?? "";
  return cmd.length > 64 ? `${cmd.slice(0, 64)}…` : cmd || "后台任务";
});

const isLongCommand = computed(() => {
  const cmd = props.job?.command ?? "";
  return cmd.length > 120 || cmd.includes("\n");
});

const sanitizedOutput = computed(() => sanitizeJobOutput(outputText.value));
const lineCount = computed(() => countOutputLines(sanitizedOutput.value));

function clearCopyFeedback() {
  if (copyResetTimer !== null) {
    clearTimeout(copyResetTimer);
    copyResetTimer = null;
  }
  copiedTarget.value = null;
}

function appendChunk(chunk: string) {
  if (!chunk) return;
  const next = outputText.value + chunk;
  if (next.length > MAX_OUTPUT_CHARS) {
    outputText.value = next.slice(next.length - MAX_OUTPUT_CHARS);
    truncated.value = true;
  } else {
    outputText.value = next;
  }
}

async function scrollOutputToBottom() {
  await nextTick();
  const el = outputPreRef.value;
  if (!el) return;
  programmaticScrollGuard = true;
  el.scrollTop = el.scrollHeight;
  if (programmaticScrollRaf !== null && typeof cancelAnimationFrame === "function") {
    cancelAnimationFrame(programmaticScrollRaf);
  }
  if (typeof requestAnimationFrame === "function") {
    programmaticScrollRaf = requestAnimationFrame(() => {
      programmaticScrollGuard = false;
      programmaticScrollRaf = null;
    });
  } else {
    programmaticScrollGuard = false;
  }
}

function handleOutputScroll() {
  if (programmaticScrollGuard) return;
  const el = outputPreRef.value;
  if (!el) return;
  const distanceToBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
  followTail.value = distanceToBottom <= NEAR_BOTTOM_THRESHOLD_PX;
}

function resumeFollowTail() {
  followTail.value = true;
  void scrollOutputToBottom();
}

function toggleWrapLines() {
  wrapLines.value = !wrapLines.value;
}

function toggleWideMode() {
  wideMode.value = !wideMode.value;
}

function toggleCommandExpanded() {
  commandExpanded.value = !commandExpanded.value;
}

async function copyText(target: "output" | "command") {
  const activeJobId = props.job?.job_id;
  const text = target === "output" ? sanitizedOutput.value : (props.job?.command ?? "");
  if (!activeJobId || !text) return;
  if (!navigator.clipboard?.writeText) {
    errorMessage.value = "当前环境不支持剪贴板写入。";
    return;
  }
  try {
    await navigator.clipboard.writeText(text);
    if (!isMounted || props.job?.job_id !== activeJobId) return;
    clearCopyFeedback();
    copiedTarget.value = target;
    copyResetTimer = setTimeout(() => {
      if (isMounted) {
        copiedTarget.value = null;
      }
      copyResetTimer = null;
    }, 1_600);
  } catch (err) {
    if (!isMounted || props.job?.job_id !== activeJobId) return;
    errorMessage.value = `复制失败：${String(err)}`;
  }
}

async function fetchOutput(reset = false, preserveError = false): Promise<void> {
  const job = props.job;
  const sid = props.sessionId?.trim();
  if (!job || !sid) return;

  const seq = ++requestSeq;
  if (reset) {
    loading.value = true;
    outputText.value = "";
    cursor.value = 0;
    exitCode.value = null;
    truncated.value = false;
    liveStatus.value = job.status;
    followTail.value = true;
    commandExpanded.value = false;
    clearCopyFeedback();
  }
  if (!preserveError) {
    errorMessage.value = null;
  }

  if (!isTauriAvailable()) {
    loading.value = false;
    errorMessage.value = "浏览器预览模式暂不支持读取后台任务输出。";
    return;
  }

  const reqOffset = reset ? 0 : cursor.value;
  try {
    const res = await jobsStore.fetchJobOutput(sid, job.job_id, reqOffset);
    if (seq !== requestSeq) return;
    if (!res) {
      errorMessage.value = `无法读取后台任务详情（${job.job_id}）。`;
      return;
    }
    const prevRunning = isJobStatusRunning(effectiveStatus.value);
    liveStatus.value = res.status;
    exitCode.value = res.exit_code ?? null;
    cursor.value = res.cursor;
    if (res.stdout_truncated || res.stderr_truncated) {
      truncated.value = true;
    }
    if (res.output) {
      appendChunk(res.output);
      if (reset || followTail.value) {
        void scrollOutputToBottom();
      }
    }
    if (prevRunning && !isJobStatusRunning(res.status)) {
      stopPolling();
    }
  } catch (err) {
    if (seq !== requestSeq) return;
    errorMessage.value = `读取任务输出失败：${String(err)}`;
    if (!isJobStatusRunning(props.job?.status)) {
      stopPolling();
    }
  } finally {
    if (seq === requestSeq) {
      loading.value = false;
    }
  }
}

function stopPolling() {
  if (pollTimer !== null) {
    clearInterval(pollTimer);
    pollTimer = null;
  }
}

function stopClock() {
  if (clockTimer !== null) {
    clearInterval(clockTimer);
    clockTimer = null;
  }
}

function syncPolling() {
  stopPolling();
  if (props.job && props.sessionId && isRunning.value && isTauriAvailable()) {
    pollTimer = setInterval(() => {
      void fetchOutput(false);
    }, POLL_INTERVAL_MS);
  }
}

async function handleKill() {
  const targetJobId = props.job?.job_id;
  if (!targetJobId || killing.value || !isRunning.value || !props.onKill) return;
  killing.value = true;
  errorMessage.value = null;
  let killFailed = false;
  try {
    const killed = await props.onKill(targetJobId);
    if (!killed && props.job?.job_id === targetJobId) {
      killFailed = true;
      errorMessage.value = "任务已结束或终止失败，请刷新查看最新状态。";
    }
    if (props.job?.job_id === targetJobId) {
      await fetchOutput(false, killFailed);
    }
  } catch (err) {
    if (props.job?.job_id === targetJobId) {
      errorMessage.value = `终止任务失败：${String(err)}`;
    }
  } finally {
    killing.value = false;
  }
}

function handleKeydown(event: KeyboardEvent) {
  if (event.key === "Escape" && props.job) {
    emit("close");
  }
}

watch(
  () => [isRunning.value, Boolean(props.job)] as const,
  ([running, open]) => {
    stopClock();
    if (running && open) {
      nowSec.value = Math.floor(Date.now() / 1000);
      clockTimer = setInterval(() => {
        nowSec.value = Math.floor(Date.now() / 1000);
      }, 1_000);
    }
  },
  { immediate: true }
);

// 切换折行 / 宽屏 / 命令展开导致日志区高度变化时，若处于自动跟随态则保持贴底。
watch([wrapLines, wideMode, commandExpanded], () => {
  if (followTail.value && sanitizedOutput.value) {
    void scrollOutputToBottom();
  }
});

watch(
  () => [props.job?.job_id, props.job?.status, props.sessionId] as const,
  (nextVal, prevVal) => {
    const nextJobId = nextVal[0];
    const nextStatus = nextVal[1];
    const nextSessionId = nextVal[2];
    const prevJobId = prevVal?.[0];
    const prevStatus = prevVal?.[1];
    const prevSessionId = prevVal?.[2];

    if (!nextJobId || !nextSessionId) {
      requestSeq += 1;
      stopPolling();
      stopClock();
      clearCopyFeedback();
      outputText.value = "";
      cursor.value = 0;
      liveStatus.value = "";
      exitCode.value = null;
      truncated.value = false;
      loading.value = false;
      errorMessage.value = null;
      return;
    }
    if (nextJobId !== prevJobId || nextSessionId !== prevSessionId) {
      void fetchOutput(true);
      syncPolling();
    } else if (isJobStatusRunning(prevStatus) && !isJobStatusRunning(nextStatus)) {
      stopPolling();
      liveStatus.value = nextStatus ?? "";
      void fetchOutput(false);
    } else {
      syncPolling();
    }
  },
  { immediate: true }
);

onMounted(() => {
  isMounted = true;
  window.addEventListener("keydown", handleKeydown);
});

onBeforeUnmount(() => {
  isMounted = false;
  window.removeEventListener("keydown", handleKeydown);
  stopPolling();
  stopClock();
  clearCopyFeedback();
  if (programmaticScrollRaf !== null && typeof cancelAnimationFrame === "function") {
    cancelAnimationFrame(programmaticScrollRaf);
    programmaticScrollRaf = null;
  }
});
</script>

<template>
  <Teleport to="body">
    <div
      v-if="job"
      class="fixed inset-0 z-50 flex justify-end bg-stone-900/25 backdrop-blur-[1px]"
      data-testid="job-detail-backdrop"
      @click.self="emit('close')"
    >
      <aside
        class="flex h-full w-full flex-col border-l border-stone-200 bg-[#fbf8f3] shadow-xl transition-[max-width] duration-200"
        :class="wideMode ? 'max-w-[92vw]' : 'max-w-[760px]'"
        data-testid="job-detail-drawer"
        role="dialog"
        aria-modal="true"
        :aria-label="titleText"
      >
        <!-- Header -->
        <header class="border-b border-stone-200/80 bg-white/85 px-4 py-3">
          <div class="flex items-start justify-between gap-3">
            <div class="flex min-w-0 flex-1 flex-wrap items-center gap-2">
              <Terminal class="h-4 w-4 shrink-0 text-stone-600" />
              <h2 class="truncate text-sm font-medium text-stone-800" data-testid="job-detail-title">
                {{ titleText }}
              </h2>
              <span
                class="shrink-0 rounded-full px-2 py-0.5 text-[10px] font-medium"
                :class="
                  isRunning
                    ? 'bg-emerald-50 text-emerald-700'
                    : isFailed
                      ? 'bg-rose-50 text-rose-700'
                      : 'bg-stone-100 text-stone-600'
                "
                data-testid="job-detail-status"
              >
                {{ statusLabel }}<template v-if="elapsedText"> · {{ elapsedText }}</template>
              </span>
              <span
                v-if="exitCode !== null"
                class="shrink-0 rounded bg-stone-100 px-1.5 py-0.5 font-mono text-[10px] text-stone-600"
                data-testid="job-detail-exit-code"
              >
                exit {{ exitCode }}
              </span>
            </div>

            <div class="flex shrink-0 items-center gap-1">
              <button
                v-if="isRunning"
                type="button"
                class="inline-flex h-7 items-center gap-1 rounded-md border border-rose-200 bg-rose-50 px-2 text-[11px] font-medium text-rose-700 transition hover:bg-rose-100 disabled:opacity-50"
                :disabled="killing"
                data-testid="job-detail-kill"
                @click="void handleKill()"
              >
                <Square class="h-3 w-3" />
                <span>终止</span>
              </button>
              <button
                type="button"
                class="inline-flex h-7 w-7 items-center justify-center rounded-md text-stone-500 transition hover:bg-stone-100 hover:text-stone-800"
                title="刷新输出"
                data-testid="job-detail-refresh"
                @click="void fetchOutput(false)"
              >
                <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': loading }" />
              </button>
              <button
                type="button"
                class="inline-flex h-7 w-7 items-center justify-center rounded-md text-stone-500 transition hover:bg-stone-100 hover:text-stone-800"
                :title="wideMode ? '恢复默认宽度' : '宽屏阅读'"
                data-testid="job-detail-wide-toggle"
                @click="toggleWideMode"
              >
                <Minimize2 v-if="wideMode" class="h-3.5 w-3.5" />
                <Maximize2 v-else class="h-3.5 w-3.5" />
              </button>
              <button
                type="button"
                class="inline-flex h-7 w-7 items-center justify-center rounded-md text-stone-500 transition hover:bg-stone-100 hover:text-stone-800"
                title="关闭 (Esc)"
                data-testid="job-detail-close"
                @click="emit('close')"
              >
                <X class="h-4 w-4" />
              </button>
            </div>
          </div>

          <!-- Command strip (collapsible for long commands + one-click copy) -->
          <div class="mt-2 flex items-start gap-2 rounded-md border border-stone-200/80 bg-stone-50/90 px-2.5 py-1.5">
            <p
              class="min-w-0 flex-1 break-all font-mono text-[11px] leading-4 text-stone-600"
              :class="!commandExpanded && isLongCommand ? 'line-clamp-2' : 'whitespace-pre-wrap'"
              data-testid="job-detail-command"
            >
              {{ job.command }}
            </p>
            <div class="flex shrink-0 items-center gap-0.5">
              <button
                v-if="isLongCommand"
                type="button"
                class="inline-flex h-5 items-center gap-0.5 rounded px-1 text-[10px] text-stone-500 transition hover:bg-stone-200/70 hover:text-stone-800"
                :title="commandExpanded ? '收起命令' : '展开完整命令'"
                data-testid="job-detail-command-toggle"
                @click="toggleCommandExpanded"
              >
                <ChevronUp v-if="commandExpanded" class="h-3 w-3" />
                <ChevronDown v-else class="h-3 w-3" />
              </button>
              <button
                type="button"
                class="inline-flex h-5 w-5 items-center justify-center rounded text-stone-400 transition hover:bg-stone-200/70 hover:text-stone-700"
                title="复制命令"
                data-testid="job-detail-copy-command"
                @click="void copyText('command')"
              >
                <Check v-if="copiedTarget === 'command'" class="h-3 w-3 text-emerald-600" />
                <Copy v-else class="h-3 w-3" />
              </button>
            </div>
          </div>
        </header>

        <!-- Body -->
        <div class="flex min-h-0 flex-1 flex-col gap-2 p-4">
          <div
            v-if="truncated"
            class="rounded-md border border-amber-200 bg-amber-50 px-3 py-1.5 text-[11px] text-amber-800"
            data-testid="job-detail-truncated"
          >
            输出超过 2MB 缓冲上限，已保留最新部分。
          </div>

          <div
            v-if="errorMessage"
            class="flex items-start gap-2 rounded-lg border border-rose-200 bg-rose-50/70 px-3 py-2 text-xs text-rose-700"
            data-testid="job-detail-error"
          >
            <AlertCircle class="mt-0.5 h-4 w-4 shrink-0" />
            <div class="min-w-0 break-words">{{ errorMessage }}</div>
          </div>

          <!-- Reading toolbar -->
          <div class="flex items-center justify-between gap-2 text-[11px] text-stone-500">
            <div class="flex items-center gap-2">
              <span class="font-mono text-stone-600" data-testid="job-detail-line-count">
                {{ lineCount }} 行
              </span>
              <span
                class="inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-[10px]"
                :class="
                  followTail
                    ? 'bg-emerald-50 text-emerald-700'
                    : 'bg-amber-50 text-amber-700'
                "
                data-testid="job-detail-follow-state"
              >
                {{ followTail ? "自动跟随" : "已暂停跟随" }}
              </span>
            </div>

            <div class="flex items-center gap-1">
              <button
                type="button"
                class="inline-flex h-6 items-center gap-1 rounded border px-2 text-[11px] transition"
                :class="
                  wrapLines
                    ? 'border-stone-300 bg-white text-stone-700 hover:bg-stone-100'
                    : 'border-stone-200 bg-stone-100 text-stone-500 hover:text-stone-800'
                "
                :title="wrapLines ? '当前：自动折行（点击切换横向滚动）' : '当前：横向滚动（点击切换自动折行）'"
                data-testid="job-detail-wrap-toggle"
                @click="toggleWrapLines"
              >
                <WrapText class="h-3 w-3" />
                <span>{{ wrapLines ? "自动折行" : "横向滚动" }}</span>
              </button>
              <button
                type="button"
                class="inline-flex h-6 items-center gap-1 rounded border border-stone-200 bg-white px-2 text-[11px] text-stone-600 transition hover:bg-stone-100 hover:text-stone-800 disabled:opacity-40"
                :disabled="!sanitizedOutput"
                title="复制清洗后的输出"
                data-testid="job-detail-copy-output"
                @click="void copyText('output')"
              >
                <Check v-if="copiedTarget === 'output'" class="h-3 w-3 text-emerald-600" />
                <Copy v-else class="h-3 w-3" />
                <span>{{ copiedTarget === 'output' ? "已复制" : "复制输出" }}</span>
              </button>
            </div>
          </div>

          <!-- Log viewport + floating jump-to-bottom button -->
          <div class="relative flex min-h-0 flex-1 flex-col">
            <pre
              ref="outputPreRef"
              class="min-h-0 flex-1 overflow-auto rounded-lg border border-stone-200/90 bg-stone-900 px-4 py-3 font-mono text-[12px] leading-[1.6] text-stone-100"
              :class="wrapLines ? 'whitespace-pre-wrap break-words' : 'whitespace-pre'"
              data-testid="job-detail-output"
              @scroll="handleOutputScroll"
            >{{ sanitizedOutput || (loading ? "正在加载输出…" : "（暂无输出）") }}</pre>

            <button
              v-if="!followTail && sanitizedOutput"
              type="button"
              class="absolute right-4 bottom-3 inline-flex items-center gap-1 rounded-full border border-stone-700 bg-stone-800/95 px-2.5 py-1 text-[11px] font-medium text-stone-100 shadow-md transition hover:bg-stone-700"
              data-testid="job-detail-follow-bottom"
              @click="resumeFollowTail"
            >
              <ArrowDownToLine class="h-3 w-3" />
              <span>回到底部</span>
            </button>
          </div>
        </div>
      </aside>
    </div>
  </Teleport>
</template>

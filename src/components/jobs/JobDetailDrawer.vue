<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { RefreshCw, X, Terminal, Square, AlertCircle } from "lucide-vue-next";
import { isTauriAvailable, safeInvoke } from "@/lib/tauri";
import { isJobStatusFailed, isJobStatusRunning } from "@/stores/jobs";
import type { BackgroundJobItem, JobOutputResponse } from "@/types/jobs";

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

const loading = ref(false);
const killing = ref(false);
const errorMessage = ref<string | null>(null);
const outputText = ref("");
const cursor = ref(0);
const liveStatus = ref<string>("");
const exitCode = ref<number | null>(null);
const truncated = ref(false);
const outputPreRef = ref<HTMLElement | null>(null);

let pollTimer: ReturnType<typeof setInterval> | null = null;
let requestSeq = 0;

const effectiveStatus = computed(() => liveStatus.value || props.job?.status || "running");
const isRunning = computed(() => isJobStatusRunning(effectiveStatus.value));
const isFailed = computed(() => isJobStatusFailed(effectiveStatus.value));

const titleText = computed(() => {
  const desc = props.job?.description?.trim();
  if (desc) return desc;
  const cmd = props.job?.command?.replace(/\s+/g, " ").trim() ?? "";
  return cmd.length > 64 ? `${cmd.slice(0, 64)}…` : cmd || "后台任务";
});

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
  if (el) {
    el.scrollTop = el.scrollHeight;
  }
}

async function fetchOutput(reset = false): Promise<void> {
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
  }
  errorMessage.value = null;

  if (!isTauriAvailable()) {
    loading.value = false;
    errorMessage.value = "浏览器预览模式暂不支持读取后台任务输出。";
    return;
  }

  const reqOffset = reset ? 0 : cursor.value;
  try {
    const res = await safeInvoke<JobOutputResponse>("job_output", {
      sessionId: sid,
      jobId: job.job_id,
      offset: reqOffset,
    });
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
      void scrollOutputToBottom();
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
  try {
    const killed = await props.onKill(targetJobId);
    if (!killed && props.job?.job_id === targetJobId) {
      errorMessage.value = "任务已结束或终止失败，请刷新查看最新状态。";
    }
    if (props.job?.job_id === targetJobId) {
      await fetchOutput(false);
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
      // 运行态切终态时立即停轮询并同步状态，再补拉最后一次增量输出，避免异常路径下定时器泄漏。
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
  window.addEventListener("keydown", handleKeydown);
});

onBeforeUnmount(() => {
  window.removeEventListener("keydown", handleKeydown);
  stopPolling();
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
        class="flex h-full w-full max-w-[600px] flex-col border-l border-stone-200 bg-[#fbf8f3] shadow-xl"
        data-testid="job-detail-drawer"
        role="dialog"
        aria-modal="true"
        :aria-label="titleText"
      >
        <!-- Header -->
        <header class="flex items-start justify-between gap-3 border-b border-stone-200/80 bg-white/80 px-4 py-3">
          <div class="min-w-0 flex-1">
            <div class="flex items-center gap-2">
              <Terminal class="h-4 w-4 shrink-0 text-stone-600" />
              <h2 class="truncate text-sm font-medium text-stone-800" data-testid="job-detail-title">
                {{ titleText }}
              </h2>
              <span
                class="shrink-0 rounded-full px-2 py-0.5 text-[10px]"
                :class="
                  isRunning
                    ? 'bg-emerald-50 text-emerald-700'
                    : isFailed
                      ? 'bg-rose-50 text-rose-700'
                      : 'bg-stone-100 text-stone-600'
                "
                data-testid="job-detail-status"
              >
                {{ effectiveStatus }}
              </span>
              <span
                v-if="exitCode !== null"
                class="shrink-0 rounded bg-stone-100 px-1.5 py-0.5 font-mono text-[10px] text-stone-600"
                data-testid="job-detail-exit-code"
              >
                exit {{ exitCode }}
              </span>
            </div>
            <p
              class="mt-1 break-all font-mono text-[11px] leading-4 text-stone-500"
              data-testid="job-detail-command"
            >
              {{ job.command }}
            </p>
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
              title="关闭 (Esc)"
              data-testid="job-detail-close"
              @click="emit('close')"
            >
              <X class="h-4 w-4" />
            </button>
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

          <pre
            ref="outputPreRef"
            class="min-h-0 flex-1 overflow-auto rounded-lg border border-stone-200/90 bg-stone-900 p-3 font-mono text-[11px] leading-5 text-stone-100 whitespace-pre-wrap break-words"
            data-testid="job-detail-output"
          >{{ outputText || (loading ? "正在加载输出…" : "（暂无输出）") }}</pre>
        </div>
      </aside>
    </div>
  </Teleport>
</template>

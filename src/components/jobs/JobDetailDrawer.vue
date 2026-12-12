<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, onMounted, ref, watch } from "vue";
import {
  AlertCircle,
  ArrowDownToLine,
  Check,
  ChevronDown,
  ChevronUp,
  Copy,
  Hash,
  Maximize2,
  Minimize2,
  RefreshCw,
  Search,
  Square,
  Terminal,
  WrapText,
  X,
} from "lucide-vue-next";
import {
  countOutputLines,
  formatJobElapsed,
  formatJobStatusZh,
  parseJobOutputAnsiLines,
  sanitizeJobOutput,
  type AnsiSegment,
} from "@/lib/jobOutputSanitizer";
import { isTauriAvailable } from "@/lib/tauri";
import { isJobStatusFailed, isJobStatusRunning, useJobsStore } from "@/stores/jobs";
import type { BackgroundJobItem } from "@/types/jobs";

interface RenderedPiece {
  text: string;
  classes: string;
  isMatch: boolean;
}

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
const KILL_CONFIRM_TTL_MS = 3_000;

const jobsStore = useJobsStore();
const loading = ref(false);
const killingJobId = ref<string | null>(null);
const errorMessage = ref<string | null>(null);
const actionError = ref<string | null>(null);
const outputText = ref("");
const cursor = ref(0);
const liveStatus = ref<string>("");
const exitCode = ref<number | null>(null);
const truncated = ref(false);
const outputPreRef = ref<HTMLElement | null>(null);
const searchInputRef = ref<HTMLInputElement | null>(null);

// 阅读体验状态
const followTail = ref(true);
const wrapLines = ref(true);
const wideMode = ref(false);
const showLineNumbers = ref(false);
const commandExpanded = ref(false);
const searchOpen = ref(false);
const searchQuery = ref("");
const searchCursor = ref(0);
const copiedTarget = ref<"output" | "command" | "pid" | "job_id" | null>(null);
const killConfirmPending = ref(false);
const nowSec = ref(Math.floor(Date.now() / 1000));
const finishedAtSec = ref<number | null>(null);

let pollTimer: ReturnType<typeof setInterval> | null = null;
let clockTimer: ReturnType<typeof setInterval> | null = null;
let copyResetTimer: ReturnType<typeof setTimeout> | null = null;
let killConfirmTimer: ReturnType<typeof setTimeout> | null = null;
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
const isKillingCurrent = computed(
  () => Boolean(props.job?.job_id) && killingJobId.value === props.job?.job_id
);
const displayError = computed(() => actionError.value || errorMessage.value);
const statusLabel = computed(() => formatJobStatusZh(effectiveStatus.value));
const elapsedText = computed(() => {
  if (isRunning.value) {
    return formatJobElapsed(props.job?.started_at, nowSec.value);
  }
  if (finishedAtSec.value !== null) {
    return formatJobElapsed(props.job?.started_at, finishedAtSec.value);
  }
  return "";
});

const titleText = computed(() => {
  const desc = props.job?.description?.trim();
  if (desc) return desc;
  const cmd = props.job?.command?.replace(/\s+/g, " ").trim() ?? "";
  return cmd.length > 64 ? `${cmd.slice(0, 64)}…` : cmd || "后台任务";
});

const shortJobId = computed(() => {
  const id = props.job?.job_id ?? "";
  return id.length > 12 ? `${id.slice(0, 12)}…` : id;
});

const isLongCommand = computed(() => {
  const cmd = props.job?.command ?? "";
  return cmd.length > 120 || cmd.includes("\n");
});

const sanitizedOutput = computed(() => sanitizeJobOutput(outputText.value));
const lineCount = computed(() => countOutputLines(sanitizedOutput.value));
const parsedAnsiLines = computed<AnsiSegment[][]>(() => parseJobOutputAnsiLines(outputText.value));
const normalizedQuery = computed(() => searchQuery.value.trim().toLowerCase());

function buildLineRenderedPieces(segs: AnsiSegment[], queryLower: string): {
  pieces: RenderedPiece[];
  matched: boolean;
} {
  if (!queryLower) {
    return {
      pieces: segs.map((seg) => ({ text: seg.text, classes: seg.classes, isMatch: false })),
      matched: false,
    };
  }
  const fullText = segs.map((s) => s.text).join("");
  const lower = fullText.toLowerCase();
  const ranges: Array<[number, number]> = [];
  if (lower.length !== fullText.length) {
    if (lower.includes(queryLower)) {
      ranges.push([0, fullText.length]);
    }
  } else {
    let pos = 0;
    while (pos < fullText.length) {
      const idx = lower.indexOf(queryLower, pos);
      if (idx === -1) break;
      ranges.push([idx, idx + queryLower.length]);
      pos = idx + queryLower.length;
    }
  }
  if (ranges.length === 0) {
    return {
      pieces: segs.map((seg) => ({ text: seg.text, classes: seg.classes, isMatch: false })),
      matched: false,
    };
  }

  const pieces: RenderedPiece[] = [];
  let segOffset = 0;
  for (const seg of segs) {
    const segEnd = segOffset + seg.text.length;
    let cursor = 0;
    for (const [rStart, rEnd] of ranges) {
      if (rEnd <= segOffset) continue;
      if (rStart >= segEnd) break;
      const localStart = Math.max(0, rStart - segOffset);
      const localEnd = Math.min(seg.text.length, rEnd - segOffset);
      if (localStart > cursor) {
        pieces.push({
          text: seg.text.slice(cursor, localStart),
          classes: seg.classes,
          isMatch: false,
        });
      }
      if (localEnd > localStart) {
        pieces.push({
          text: seg.text.slice(localStart, localEnd),
          classes: seg.classes,
          isMatch: true,
        });
      }
      cursor = Math.max(cursor, localEnd);
    }
    if (cursor < seg.text.length) {
      pieces.push({
        text: seg.text.slice(cursor),
        classes: seg.classes,
        isMatch: false,
      });
    }
    segOffset = segEnd;
  }
  return { pieces, matched: true };
}

const renderedRows = computed(() => {
  const q = normalizedQuery.value;
  return parsedAnsiLines.value.map((segs, lineIndex) => {
    const { pieces, matched } = buildLineRenderedPieces(segs, q);
    return { lineIndex, pieces, matched };
  });
});

const matchLineIndices = computed(() =>
  renderedRows.value.filter((row) => row.matched).map((row) => row.lineIndex)
);

const activeMatchLineIndex = computed(() => {
  const matches = matchLineIndices.value;
  if (matches.length === 0) return -1;
  return matches[searchCursor.value % matches.length] ?? -1;
});

const lineNumWidth = computed(() => {
  const digits = Math.max(2, String(Math.max(1, renderedRows.value.length)).length);
  return `${digits + 1}ch`;
});

function clearCopyFeedback() {
  if (copyResetTimer !== null) {
    clearTimeout(copyResetTimer);
    copyResetTimer = null;
  }
  copiedTarget.value = null;
}

function clearKillConfirm() {
  if (killConfirmTimer !== null) {
    clearTimeout(killConfirmTimer);
    killConfirmTimer = null;
  }
  killConfirmPending.value = false;
}

function armKillConfirm() {
  clearKillConfirm();
  killConfirmPending.value = true;
  killConfirmTimer = setTimeout(() => {
    if (isMounted) {
      killConfirmPending.value = false;
    }
    killConfirmTimer = null;
  }, KILL_CONFIRM_TTL_MS);
}

function openSearch() {
  searchOpen.value = true;
  void nextTick(() => {
    searchInputRef.value?.focus();
    searchInputRef.value?.select();
  });
}

function closeSearch() {
  searchOpen.value = false;
  searchQuery.value = "";
  searchCursor.value = 0;
}

function scrollToLineIndex(lineIdx: number) {
  if (lineIdx < 0) return;
  followTail.value = false;
  void nextTick(() => {
    const el = outputPreRef.value?.querySelector<HTMLElement>(`[data-line-index="${lineIdx}"]`);
    if (el && typeof el.scrollIntoView === "function") {
      el.scrollIntoView({ block: "center" });
    }
  });
}

function stepSearchMatch(delta: 1 | -1) {
  const total = matchLineIndices.value.length;
  if (total === 0) return;
  searchCursor.value = (searchCursor.value + delta + total) % total;
  scrollToLineIndex(matchLineIndices.value[searchCursor.value]);
}

function handleSearchEnter(event: KeyboardEvent) {
  if (event.isComposing || event.keyCode === 229) return;
  event.preventDefault();
  stepSearchMatch(event.shiftKey ? -1 : 1);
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

function toggleLineNumbers() {
  showLineNumbers.value = !showLineNumbers.value;
}

function toggleCommandExpanded() {
  commandExpanded.value = !commandExpanded.value;
}

async function copyText(target: "output" | "command" | "pid" | "job_id") {
  const activeJobId = props.job?.job_id;
  if (!activeJobId) return;
  let text = "";
  if (target === "output") {
    text = sanitizedOutput.value;
  } else if (target === "command") {
    text = props.job?.command ?? "";
  } else if (target === "pid") {
    text = props.job?.pid ? String(props.job.pid) : "";
  } else {
    text = activeJobId;
  }
  if (!text) return;
  if (!navigator.clipboard?.writeText) {
    actionError.value = "当前环境不支持剪贴板写入。";
    return;
  }
  try {
    await navigator.clipboard.writeText(text);
    if (!isMounted || props.job?.job_id !== activeJobId) return;
    actionError.value = null;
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
    actionError.value = `复制失败：${String(err)}`;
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
    finishedAtSec.value = null;
    followTail.value = true;
    commandExpanded.value = false;
    actionError.value = null;
    closeSearch();
    clearCopyFeedback();
    clearKillConfirm();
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
      if (finishedAtSec.value === null) {
        finishedAtSec.value = Math.floor(Date.now() / 1000);
      }
      clearKillConfirm();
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
  if (!targetJobId || killingJobId.value === targetJobId || !isRunning.value || !props.onKill) {
    return;
  }
  clearKillConfirm();
  killingJobId.value = targetJobId;
  actionError.value = null;
  errorMessage.value = null;
  let killFailed = false;
  try {
    const killed = await props.onKill(targetJobId);
    if (!killed && props.job?.job_id === targetJobId) {
      killFailed = true;
      actionError.value = "任务已结束或终止失败，请刷新查看最新状态。";
    }
    if (props.job?.job_id === targetJobId) {
      await fetchOutput(false, killFailed);
    }
  } catch (err) {
    if (props.job?.job_id === targetJobId) {
      actionError.value = `终止任务失败：${String(err)}`;
    }
  } finally {
    if (killingJobId.value === targetJobId) {
      killingJobId.value = null;
    }
  }
}

function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  const tag = target.tagName;
  return tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || target.isContentEditable;
}

function handleKeydown(event: KeyboardEvent) {
  if (!props.job) return;
  if (event.isComposing || event.keyCode === 229) return;

  // Ctrl/Cmd + F 打开日志内搜索
  if ((event.ctrlKey || event.metaKey) && !event.altKey && event.key.toLowerCase() === "f") {
    event.preventDefault();
    openSearch();
    return;
  }

  if (event.key === "Escape") {
    event.preventDefault();
    if (searchOpen.value) {
      closeSearch();
      return;
    }
    if (killConfirmPending.value) {
      clearKillConfirm();
      return;
    }
    emit("close");
    return;
  }

  if (event.ctrlKey || event.metaKey || event.altKey || isEditableTarget(event.target)) {
    return;
  }
  if (event.repeat) return;

  if (event.key === "x" || event.key === "X") {
    if (isRunning.value && props.onKill && !isKillingCurrent.value) {
      event.preventDefault();
      if (killConfirmPending.value) {
        void handleKill();
      } else {
        armKillConfirm();
      }
    }
    return;
  }

  // 按下其他快捷键自动取消待确认终止态
  if (killConfirmPending.value) {
    clearKillConfirm();
  }

  if (event.key === "/") {
    event.preventDefault();
    openSearch();
  } else if (event.key === "#") {
    event.preventDefault();
    toggleLineNumbers();
  } else if (event.key === "w" || event.key === "W") {
    event.preventDefault();
    toggleWrapLines();
  } else if (event.key === "r" || event.key === "R") {
    event.preventDefault();
    actionError.value = null;
    void fetchOutput(false);
  } else if (event.key === "e" || event.key === "E") {
    if (isLongCommand.value) {
      event.preventDefault();
      toggleCommandExpanded();
    }
  } else if (event.key === "G") {
    event.preventDefault();
    resumeFollowTail();
  } else if (event.key === "c" || event.key === "C") {
    const selection = typeof window !== "undefined" ? window.getSelection()?.toString() : "";
    if (!selection && sanitizedOutput.value) {
      event.preventDefault();
      void copyText("output");
    }
  }
}

watch(searchQuery, () => {
  searchCursor.value = 0;
  if (matchLineIndices.value.length > 0) {
    scrollToLineIndex(matchLineIndices.value[0]);
  }
});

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
watch([wrapLines, wideMode, commandExpanded, showLineNumbers], () => {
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
      clearKillConfirm();
      closeSearch();
      outputText.value = "";
      cursor.value = 0;
      liveStatus.value = "";
      exitCode.value = null;
      finishedAtSec.value = null;
      truncated.value = false;
      loading.value = false;
      errorMessage.value = null;
      actionError.value = null;
      return;
    }
    if (nextJobId !== prevJobId || nextSessionId !== prevSessionId) {
      void fetchOutput(true);
      syncPolling();
    } else if (isJobStatusRunning(prevStatus) && !isJobStatusRunning(nextStatus)) {
      if (finishedAtSec.value === null) {
        finishedAtSec.value = Math.floor(Date.now() / 1000);
      }
      clearKillConfirm();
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
  clearKillConfirm();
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
      class="fixed inset-0 z-50 flex justify-end bg-black/45 backdrop-blur-[1px]"
      data-testid="job-detail-backdrop"
      @click.self="emit('close')"
    >
      <aside
        class="flex h-full w-full flex-col border-l border-stone-200/80 bg-[#fbf8f3] text-stone-800 shadow-xl transition-[max-width] duration-200"
        :class="wideMode ? 'max-w-[92vw]' : 'max-w-[760px]'"
        data-testid="job-detail-drawer"
        role="dialog"
        aria-modal="true"
        :aria-label="titleText"
      >
        <!-- Process Header -->
        <header class="border-b border-stone-200/70 bg-[#faf6ef] px-4 py-2.5">
          <div class="flex items-center justify-between gap-3">
            <div class="flex min-w-0 flex-1 flex-wrap items-center gap-2">
              <Terminal class="h-4 w-4 shrink-0 text-emerald-600" />
              <h2
                class="truncate text-[13px] font-medium text-stone-800"
                data-testid="job-detail-title"
              >
                {{ titleText }}
              </h2>
              <span
                class="inline-flex shrink-0 items-center gap-1.5 rounded-full border px-2 py-0.5 text-[10px] font-medium"
                :class="
                  isRunning
                    ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-600'
                    : isFailed
                      ? 'border-rose-500/30 bg-rose-500/10 text-rose-600'
                      : 'border-stone-200 bg-stone-100 text-stone-500'
                "
                data-testid="job-detail-status"
              >
                <span
                  class="h-1.5 w-1.5 rounded-full"
                  :class="
                    isRunning
                      ? 'animate-pulse bg-emerald-500'
                      : isFailed
                        ? 'bg-rose-500'
                        : 'bg-stone-400'
                  "
                />
                <span>{{ statusLabel }}<template v-if="elapsedText"> · {{ elapsedText }}</template></span>
              </span>
              <span
                v-if="exitCode !== null"
                class="shrink-0 rounded border px-1.5 py-0.5 font-mono text-[10px]"
                :class="
                  exitCode === 0
                    ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-600'
                    : 'border-rose-500/30 bg-rose-500/10 text-rose-600'
                "
                data-testid="job-detail-exit-code"
              >
                exit {{ exitCode }}
              </span>
              <button
                v-if="job.pid"
                type="button"
                class="shrink-0 rounded border border-stone-200 bg-white/70 px-1.5 py-0.5 font-mono text-[10px] text-stone-500 transition hover:border-stone-300 hover:text-stone-800"
                title="点击复制 PID"
                data-testid="job-detail-pid"
                @click="void copyText('pid')"
              >
                {{ copiedTarget === "pid" ? "PID 已复制" : `PID ${job.pid}` }}
              </button>
              <button
                type="button"
                class="shrink-0 rounded border border-stone-200 bg-white/70 px-1.5 py-0.5 font-mono text-[10px] text-stone-500 transition hover:border-stone-300 hover:text-stone-800"
                :title="`点击复制 Job ID: ${job.job_id}`"
                data-testid="job-detail-id"
                @click="void copyText('job_id')"
              >
                {{ copiedTarget === "job_id" ? "ID 已复制" : `#${shortJobId}` }}
              </button>
            </div>

            <div class="flex shrink-0 items-center gap-1">
              <button
                v-if="isRunning && onKill"
                type="button"
                class="inline-flex h-7 items-center gap-1 rounded border px-2 text-[11px] font-medium transition disabled:opacity-50"
                :class="
                  killConfirmPending
                    ? 'border-rose-500 bg-rose-600 text-white hover:bg-rose-700'
                    : 'border-rose-500/40 bg-rose-500/10 text-rose-600 hover:bg-rose-500/20'
                "
                :disabled="isKillingCurrent"
                :title="killConfirmPending ? '再次按 x 或点击确认终止' : '终止进程（连按两次 x）'"
                data-testid="job-detail-kill"
                @click="void handleKill()"
              >
                <Square class="h-3 w-3" />
                <span>{{ killConfirmPending ? "再按 x 确认" : "终止" }}</span>
              </button>
              <button
                type="button"
                class="inline-flex h-7 w-7 items-center justify-center rounded text-stone-500 transition hover:bg-stone-200/70 hover:text-stone-800"
                title="刷新输出 (r)"
                data-testid="job-detail-refresh"
                @click="
                  actionError = null;
                  void fetchOutput(false);
                "
              >
                <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': loading }" />
              </button>
              <button
                type="button"
                class="inline-flex h-7 w-7 items-center justify-center rounded text-stone-500 transition hover:bg-stone-200/70 hover:text-stone-800"
                :title="wideMode ? '恢复默认宽度' : '宽屏终端'"
                data-testid="job-detail-wide-toggle"
                @click="toggleWideMode"
              >
                <Minimize2 v-if="wideMode" class="h-3.5 w-3.5" />
                <Maximize2 v-else class="h-3.5 w-3.5" />
              </button>
              <button
                type="button"
                class="inline-flex h-7 w-7 items-center justify-center rounded text-stone-500 transition hover:bg-stone-200/70 hover:text-stone-800"
                title="关闭 (Esc)"
                data-testid="job-detail-close"
                @click="emit('close')"
              >
                <X class="h-4 w-4" />
              </button>
            </div>
          </div>
        </header>

        <!-- Embedded Shell Command Strip -->
        <div
          class="flex items-start gap-2 border-b border-stone-200/70 bg-[#faf6ef] px-4 py-2 font-mono text-[12px]"
        >
          <span class="select-none font-semibold text-emerald-600">$</span>
          <p
            class="min-w-0 flex-1 break-all leading-[1.45] text-stone-800"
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
              :title="commandExpanded ? '收起命令 (e)' : '展开完整命令 (e)'"
              data-testid="job-detail-command-toggle"
              @click="toggleCommandExpanded"
            >
              <ChevronUp v-if="commandExpanded" class="h-3 w-3" />
              <ChevronDown v-else class="h-3 w-3" />
            </button>
            <button
              type="button"
              class="inline-flex h-5 w-5 items-center justify-center rounded text-stone-500 transition hover:bg-stone-200/70 hover:text-stone-800"
              title="复制命令"
              data-testid="job-detail-copy-command"
              @click="void copyText('command')"
            >
              <Check v-if="copiedTarget === 'command'" class="h-3 w-3 text-emerald-600" />
              <Copy v-else class="h-3 w-3" />
            </button>
          </div>
        </div>

        <!-- In-Log Search Bar -->
        <div
          v-if="searchOpen"
          class="flex items-center gap-2 border-b border-stone-200/70 bg-[#faf6ef] px-4 py-1.5 text-xs"
          data-testid="job-detail-search-bar"
        >
          <Search class="h-3.5 w-3.5 shrink-0 text-stone-500" />
          <input
            ref="searchInputRef"
            v-model="searchQuery"
            type="text"
            placeholder="搜索日志关键字… (Enter 下一个 / Shift+Enter 上一个 / Esc 关闭)"
            class="min-w-0 flex-1 bg-transparent font-mono text-[12px] text-stone-800 placeholder-stone-400 focus:outline-none"
            data-testid="job-detail-search-input"
            @keydown.enter="handleSearchEnter"
          />
          <span
            v-if="normalizedQuery"
            class="shrink-0 font-mono text-[11px] text-stone-500"
            data-testid="job-detail-search-count"
          >
            {{
              matchLineIndices.length > 0
                ? `${(searchCursor % matchLineIndices.length) + 1}/${matchLineIndices.length}`
                : "0/0"
            }}
          </span>
          <button
            type="button"
            class="inline-flex h-5 w-5 items-center justify-center rounded text-stone-500 transition hover:bg-stone-200/70 hover:text-stone-800 disabled:opacity-35"
            :disabled="matchLineIndices.length === 0"
            title="上一处匹配"
            data-testid="job-detail-search-prev"
            @click="stepSearchMatch(-1)"
          >
            <ChevronUp class="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            class="inline-flex h-5 w-5 items-center justify-center rounded text-stone-500 transition hover:bg-stone-200/70 hover:text-stone-800 disabled:opacity-35"
            :disabled="matchLineIndices.length === 0"
            title="下一处匹配"
            data-testid="job-detail-search-next"
            @click="stepSearchMatch(1)"
          >
            <ChevronDown class="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            class="inline-flex h-5 w-5 items-center justify-center rounded text-stone-500 transition hover:bg-stone-200/70 hover:text-stone-800"
            title="关闭搜索 (Esc)"
            data-testid="job-detail-search-close"
            @click="closeSearch"
          >
            <X class="h-3.5 w-3.5" />
          </button>
        </div>

        <!-- Alerts -->
        <div
          v-if="truncated || displayError"
          class="flex flex-col gap-1.5 border-b border-stone-200/70 bg-[#faf6ef] px-4 py-2"
        >
          <div
            v-if="truncated"
            class="rounded border border-amber-300 bg-amber-50 px-2.5 py-1 text-[11px] text-amber-600"
            data-testid="job-detail-truncated"
          >
            输出超过 2MB 缓冲上限，已保留最新部分。
          </div>
          <div
            v-if="displayError"
            class="flex items-start gap-2 rounded border border-rose-300 bg-rose-50 px-2.5 py-1.5 text-xs text-rose-600"
            data-testid="job-detail-error"
          >
            <AlertCircle class="mt-0.5 h-3.5 w-3.5 shrink-0" />
            <div class="min-w-0 break-words">{{ displayError }}</div>
          </div>
        </div>

        <!-- Terminal Output Viewport (Safe SGR spans + Search highlight + Optional line numbers) -->
        <div class="relative flex min-h-0 flex-1 flex-col bg-white">
          <pre
            ref="outputPreRef"
            class="min-h-0 flex-1 overflow-auto px-4 py-3 font-mono text-[12px] leading-[1.6] selection:bg-amber-200/60"
            :class="[wrapLines ? 'whitespace-pre-wrap break-words' : 'whitespace-pre', renderedRows.length === 0 ? 'text-stone-400' : 'text-stone-800']"
            data-testid="job-detail-output"
            @scroll="handleOutputScroll"
          ><template v-if="renderedRows.length > 0"><template v-for="(row, rIdx) in renderedRows" :key="row.lineIndex"><span
            :data-line-index="row.lineIndex"
            :class="row.lineIndex === activeMatchLineIndex ? 'bg-amber-100/70' : ''"
          ><span
            v-if="showLineNumbers"
            class="mr-3 inline-block select-none text-right text-stone-400"
            :style="{ minWidth: lineNumWidth }"
            data-testid="job-detail-line-num"
          >{{ row.lineIndex + 1 }}</span><template v-for="(piece, pIdx) in row.pieces" :key="pIdx"><mark
            v-if="piece.isMatch"
            class="rounded-sm bg-amber-200/80 px-0.5 text-stone-900"
            data-testid="job-detail-search-mark"
          >{{ piece.text }}</mark><span v-else :class="piece.classes">{{ piece.text }}</span></template></span><template v-if="rIdx < renderedRows.length - 1">{{ "\n" }}</template></template></template><template v-else>{{ loading ? "正在加载输出…" : isRunning ? "（等待进程输出…）" : "（暂无输出）" }}</template></pre>

          <button
            v-if="!followTail && sanitizedOutput"
            type="button"
            class="absolute right-4 bottom-3 inline-flex items-center gap-1 rounded-full border border-stone-200 bg-white/95 px-2.5 py-1 text-[11px] font-medium text-stone-700 shadow-lg transition hover:border-stone-300 hover:bg-stone-100"
            title="回到底部并恢复跟随 (G)"
            data-testid="job-detail-follow-bottom"
            @click="resumeFollowTail"
          >
            <ArrowDownToLine class="h-3 w-3 text-emerald-600" />
            <span>回到底部</span>
          </button>
        </div>

        <!-- Compact Terminal Footer Status Bar -->
        <footer
          class="flex items-center justify-between gap-2 border-t border-stone-200/70 bg-[#faf6ef] px-4 py-1.5 text-[11px] text-stone-500"
        >
          <div class="flex min-w-0 items-center gap-2">
            <span class="shrink-0 font-mono text-stone-600" data-testid="job-detail-line-count">
              {{ lineCount }} 行
            </span>
            <span
              class="inline-flex shrink-0 items-center gap-1 rounded-full border px-2 py-0.5 text-[10px]"
              :class="
                followTail
                  ? 'border-emerald-500/30 bg-emerald-500/10 text-emerald-600'
                  : 'border-amber-500/30 bg-amber-500/10 text-amber-600'
              "
              data-testid="job-detail-follow-state"
            >
              {{ followTail ? "自动跟随" : "已暂停跟随" }}
            </span>
            <span
              v-if="killConfirmPending"
              class="truncate font-mono text-[10px] font-medium text-rose-600"
              data-testid="job-detail-kill-confirm-hint"
            >
              再次按 x 确认终止 · Esc 取消
            </span>
            <span v-else class="hidden truncate font-mono text-[10px] text-stone-500 sm:inline">
              / 搜索 · # 行号 · w 折行 · c 复制 · G 回底<template v-if="isRunning && onKill"> · xx 终止</template>
            </span>
          </div>

          <div class="flex shrink-0 items-center gap-1">
            <button
              type="button"
              class="inline-flex h-6 items-center gap-1 rounded border px-1.5 text-[11px] transition"
              :class="
                searchOpen
                  ? 'border-emerald-500/40 bg-emerald-500/10 text-emerald-600'
                  : 'border-stone-200 bg-white/70 text-stone-500 hover:border-stone-300 hover:text-stone-800'
              "
              title="搜索日志 (/ 或 Ctrl+F)"
              data-testid="job-detail-search-toggle"
              @click="searchOpen ? closeSearch() : openSearch()"
            >
              <Search class="h-3 w-3" />
            </button>
            <button
              type="button"
              class="inline-flex h-6 items-center gap-1 rounded border px-1.5 text-[11px] transition"
              :class="
                showLineNumbers
                  ? 'border-stone-300 bg-stone-200 text-stone-800 hover:bg-stone-300'
                  : 'border-stone-200 bg-white/70 text-stone-500 hover:border-stone-300 hover:text-stone-800'
              "
              title="切换行号 (#)"
              data-testid="job-detail-linenum-toggle"
              @click="toggleLineNumbers"
            >
              <Hash class="h-3 w-3" />
            </button>
            <button
              type="button"
              class="inline-flex h-6 items-center gap-1 rounded border px-2 text-[11px] transition"
              :class="
                wrapLines
                  ? 'border-stone-300 bg-stone-200 text-stone-800 hover:bg-stone-300'
                  : 'border-stone-200 bg-white/70 text-stone-500 hover:border-stone-300 hover:text-stone-800'
              "
              :title="wrapLines ? '当前：自动折行（w 切换横向滚动）' : '当前：横向滚动（w 切换自动折行）'"
              data-testid="job-detail-wrap-toggle"
              @click="toggleWrapLines"
            >
              <WrapText class="h-3 w-3" />
              <span>{{ wrapLines ? "自动折行" : "横向滚动" }}</span>
            </button>
            <button
              type="button"
              class="inline-flex h-6 items-center gap-1 rounded border border-stone-300 bg-stone-100 px-2 text-[11px] text-stone-700 transition hover:bg-stone-200 disabled:opacity-40"
              :disabled="!sanitizedOutput"
              title="复制清洗后的输出 (c)"
              data-testid="job-detail-copy-output"
              @click="void copyText('output')"
            >
              <Check v-if="copiedTarget === 'output'" class="h-3 w-3 text-emerald-600" />
              <Copy v-else class="h-3 w-3" />
              <span>{{ copiedTarget === "output" ? "已复制" : "复制输出" }}</span>
            </button>
          </div>
        </footer>
      </aside>
    </div>
  </Teleport>
</template>

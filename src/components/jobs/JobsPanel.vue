<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from "vue";
import { ChevronRight, Terminal, ExternalLink } from "lucide-vue-next";
import { isJobStatusFailed, isJobStatusRunning, useJobsStore } from "@/stores/jobs";
import type { BackgroundJobItem } from "@/types/jobs";

defineProps<{ open: boolean }>();
const emit = defineEmits<{ toggle: [] }>();

const jobsStore = useJobsStore();
const nowSec = ref(Math.floor(Date.now() / 1000));
let clockTimer: ReturnType<typeof setInterval> | null = null;

const jobs = computed(() => jobsStore.jobs);

function dotClass(status: string): string {
  if (isJobStatusRunning(status)) return "bg-emerald-500 animate-pulse";
  if (isJobStatusFailed(status)) return "bg-rose-400";
  const s = status.trim().toLowerCase();
  if (s === "killed" || s === "canceled" || s === "cancelled" || s === "stopped") {
    return "bg-stone-300";
  }
  return "bg-emerald-400";
}

function primaryText(job: BackgroundJobItem): string {
  const desc = job.description?.trim();
  if (desc) return desc;
  const single = job.command.replace(/\s+/g, " ").trim();
  return single.length > 60 ? `${single.slice(0, 60)}…` : single;
}

function elapsedLabel(job: BackgroundJobItem): string {
  if (!isJobStatusRunning(job.status) || !job.started_at) return "";
  const secs = Math.max(0, nowSec.value - job.started_at);
  if (secs === 0) return "";
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  if (mins < 60) return `${mins}m${secs % 60}s`;
  return `${Math.floor(mins / 60)}h${mins % 60}m`;
}

function handleJobClick(job: BackgroundJobItem) {
  jobsStore.openJobDetail(job.job_id);
}

function stopClock() {
  if (clockTimer !== null) {
    clearInterval(clockTimer);
    clockTimer = null;
  }
}

watch(
  () => jobsStore.runningCount > 0,
  (hasRunning) => {
    stopClock();
    if (hasRunning) {
      nowSec.value = Math.floor(Date.now() / 1000);
      clockTimer = setInterval(() => {
        nowSec.value = Math.floor(Date.now() / 1000);
      }, 1_000);
    }
  },
  { immediate: true }
);

onBeforeUnmount(() => {
  stopClock();
});
</script>

<template>
  <section class="collapsible-shell border-b border-stone-200/60 pb-4" :data-open="open">
    <button
      class="flex w-full items-center justify-between gap-3 text-left"
      type="button"
      data-testid="jobs-panel-toggle"
      @click="emit('toggle')"
    >
      <div class="flex items-center gap-2 text-[11px] uppercase tracking-[0.18em] text-stone-500">
        <Terminal class="h-3.5 w-3.5" />
        <span>后台任务</span>
      </div>
      <div class="flex items-center gap-2">
        <span class="text-[10px] leading-[1.2] text-stone-400" data-testid="jobs-panel-count">
          {{ jobsStore.runningCount > 0 ? `${jobsStore.runningCount}/${jobs.length}` : jobs.length }}
        </span>
        <ChevronRight
          class="h-3.5 w-3.5 shrink-0 text-stone-300 transition duration-200"
          :class="{ 'rotate-90': open }"
        />
      </div>
    </button>

    <div class="collapsible-body">
      <div class="collapsible-content mt-2 space-y-2">
        <div
          v-if="jobs.length === 0"
          class="px-1 text-[10px] leading-5 text-stone-400"
          data-testid="jobs-panel-empty"
        >
          当前没有后台任务
        </div>

        <div
          v-else
          class="rounded-[0.55rem] border border-stone-200/80 bg-[#fbf8f3] px-2.5 py-2"
          data-testid="jobs-panel-list"
        >
          <ul class="space-y-1">
            <li
              v-for="job in jobs"
              :key="job.job_id"
              data-testid="jobs-panel-item"
              :data-status="job.status"
            >
              <button
                type="button"
                class="flex w-full cursor-pointer items-center gap-1.5 rounded px-1.5 py-1 text-left transition hover:bg-stone-200/50"
                title="点击查看后台任务详情与输出"
                @click="handleJobClick(job)"
              >
                <span
                  class="h-1.5 w-1.5 shrink-0 rounded-full transition-colors duration-200"
                  :class="dotClass(job.status)"
                  role="img"
                  :aria-label="job.status"
                />
                <span class="min-w-0 flex-1 truncate text-[11px] leading-4 text-stone-700">
                  {{ primaryText(job) }}
                </span>
                <span
                  v-if="elapsedLabel(job)"
                  class="shrink-0 font-mono text-[10px] text-stone-400"
                >
                  {{ elapsedLabel(job) }}
                </span>
                <ExternalLink class="h-2.5 w-2.5 shrink-0 text-stone-400" />
              </button>
            </li>
          </ul>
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

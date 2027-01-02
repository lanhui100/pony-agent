<script setup lang="ts">
import { computed } from "vue";
import { Gauge, Timer } from "lucide-vue-next";
import Tooltip from "@/components/ui/Tooltip.vue";

const CONTEXT_WARN_THRESHOLD = 70;
const CACHE_HIT_WARN_THRESHOLD = 90;
const CACHE_HIT_WARMUP_TOOL_CALLS = 2;

const props = defineProps<{
  contextDisplayTokens: number | null;
  contextWindowTokens: number | null;
  cacheHitRatio?: string | null;
  toolCallCount?: number | null;
  ttftMs?: number | null;
  tokenGenerationSpeed?: number | null;
}>();

const RING_RADIUS = 6.2;
const RING_CIRCUMFERENCE = 2 * Math.PI * RING_RADIUS;

function ringDashOffset(pct: number): number {
  const clamped = Math.min(100, Math.max(0, pct));
  return RING_CIRCUMFERENCE * (1 - clamped / 100);
}

function formatCompact(value: number): string {
  if (value >= 1_000_000) {
    return `${(value / 1_000_000).toFixed(1).replace(/\.0$/, "")}M`;
  }
  if (value >= 1_000) {
    return `${(value / 1_000).toFixed(1).replace(/\.0$/, "")}k`;
  }
  return `${Math.round(value)}`;
}

const showContext = computed(
  () =>
    typeof props.contextDisplayTokens === "number" &&
    Number.isFinite(props.contextDisplayTokens) &&
    props.contextDisplayTokens > 0 &&
    typeof props.contextWindowTokens === "number" &&
    Number.isFinite(props.contextWindowTokens) &&
    props.contextWindowTokens > 0,
);

const contextPct = computed(() => {
  if (!showContext.value) return 0;
  const tokens = props.contextDisplayTokens as number;
  const windowTokens = props.contextWindowTokens as number;
  return Math.min(100, Math.max(1, Math.round((tokens / windowTokens) * 100)));
});

const contextRingColor = computed(() =>
  contextPct.value > CONTEXT_WARN_THRESHOLD ? "#d97706" : "#78716c",
);

const contextTextClass = computed(() =>
  contextPct.value > CONTEXT_WARN_THRESHOLD ? "text-amber-700" : "text-stone-500",
);

const contextTooltip = computed(() => {
  if (!showContext.value) return "";
  const tokens = props.contextDisplayTokens as number;
  const windowTokens = props.contextWindowTokens as number;
  const base = `当前对话已使用 ${contextPct.value}% 上下文空间（${formatCompact(tokens)} / ${formatCompact(windowTokens)}）`;
  return contextPct.value > CONTEXT_WARN_THRESHOLD ? `${base}，接近上限，建议适时压缩` : base;
});

const cachePct = computed<number | null>(() => {
  if (typeof props.cacheHitRatio !== "string") return null;
  const trimmed = props.cacheHitRatio.trim().replace(/%$/, "");
  if (!trimmed) return null;
  const parsed = Number.parseFloat(trimmed);
  if (!Number.isFinite(parsed) || parsed <= 0 || parsed > 100) return null;
  return Math.round(parsed);
});

const isCacheHitLow = computed(
  () =>
    cachePct.value !== null &&
    (props.toolCallCount ?? 0) >= CACHE_HIT_WARMUP_TOOL_CALLS &&
    cachePct.value < CACHE_HIT_WARN_THRESHOLD,
);

const cacheRingColor = computed(() =>
  isCacheHitLow.value ? "#d97706" : "#78716c",
);

const cacheTextClass = computed(() =>
  isCacheHitLow.value ? "text-amber-700" : "text-stone-500",
);

const cacheTooltip = computed(() => {
  if (cachePct.value === null) return "";
  return isCacheHitLow.value
    ? `缓存命中率偏低（${cachePct.value}%）`
    : `${cachePct.value}% 的上下文命中缓存，响应更快`;
});

const ttftLabel = computed<string | null>(() => {
  if (
    typeof props.ttftMs !== "number" ||
    !Number.isFinite(props.ttftMs) ||
    props.ttftMs <= 0
  ) {
    return null;
  }
  if (props.ttftMs < 100) {
    return `${Math.round(props.ttftMs)}ms`;
  }
  return `${(props.ttftMs / 1000).toFixed(1)}s`;
});

const speedLabel = computed<string | null>(() => {
  if (
    typeof props.tokenGenerationSpeed !== "number" ||
    !Number.isFinite(props.tokenGenerationSpeed) ||
    props.tokenGenerationSpeed <= 0
  ) {
    return null;
  }
  return `${Math.round(props.tokenGenerationSpeed)} t/s`;
});

const hasAnyMetric = computed(
  () =>
    showContext.value ||
    cachePct.value !== null ||
    ttftLabel.value !== null ||
    speedLabel.value !== null,
);
</script>

<template>
  <div
    v-if="hasAnyMetric"
    data-testid="composer-telemetry-bar"
    class="mx-auto mt-1.5 flex w-full max-w-[46.4rem] flex-wrap items-center justify-center gap-x-4 gap-y-1 text-[11px] leading-4 text-stone-500 tabular-nums pointer-events-auto"
  >
    <Tooltip v-if="showContext" :text="contextTooltip">
      <span
        data-testid="telemetry-context"
        class="inline-flex items-center gap-1"
        :class="contextTextClass"
      >
        <svg
          width="13"
          height="13"
          viewBox="0 0 18 18"
          class="shrink-0 -rotate-90"
          aria-hidden="true"
        >
          <circle
            cx="9"
            cy="9"
            :r="RING_RADIUS"
            fill="none"
            stroke="currentColor"
            stroke-opacity="0.18"
            stroke-width="2"
          />
          <circle
            cx="9"
            cy="9"
            :r="RING_RADIUS"
            fill="none"
            :stroke="contextRingColor"
            stroke-width="2"
            stroke-linecap="round"
            :stroke-dasharray="RING_CIRCUMFERENCE"
            :stroke-dashoffset="ringDashOffset(contextPct)"
          />
        </svg>
        <span>上下文 {{ contextPct }}%</span>
      </span>
    </Tooltip>

    <Tooltip v-if="cachePct !== null" :text="cacheTooltip">
      <span
        data-testid="telemetry-cache"
        class="inline-flex items-center gap-1"
        :class="cacheTextClass"
      >
        <svg
          width="13"
          height="13"
          viewBox="0 0 18 18"
          class="shrink-0 -rotate-90"
          aria-hidden="true"
        >
          <circle
            cx="9"
            cy="9"
            :r="RING_RADIUS"
            fill="none"
            stroke="currentColor"
            stroke-opacity="0.18"
            stroke-width="2"
          />
          <circle
            cx="9"
            cy="9"
            :r="RING_RADIUS"
            fill="none"
            :stroke="cacheRingColor"
            stroke-width="2"
            stroke-linecap="round"
            :stroke-dasharray="RING_CIRCUMFERENCE"
            :stroke-dashoffset="ringDashOffset(cachePct)"
          />
        </svg>
        <span>缓存 {{ cachePct }}%</span>
      </span>
    </Tooltip>

    <Tooltip v-if="ttftLabel !== null" text="发出消息到看到首字的等待时间">
      <span
        data-testid="telemetry-ttft"
        class="inline-flex items-center gap-1 text-stone-500"
      >
        <Timer class="h-3 w-3 shrink-0 text-stone-400" aria-hidden="true" />
        <span>首字 {{ ttftLabel }}</span>
      </span>
    </Tooltip>

    <Tooltip v-if="speedLabel !== null" text="当前回答生成速度">
      <span
        data-testid="telemetry-speed"
        class="inline-flex items-center gap-1 text-stone-500"
      >
        <Gauge class="h-3 w-3 shrink-0 text-stone-400" aria-hidden="true" />
        <span>{{ speedLabel }}</span>
      </span>
    </Tooltip>
  </div>
</template>

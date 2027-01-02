<script setup lang="ts">
import { computed, ref } from "vue";
import { ArrowUp, Clock, Trash2, Zap } from "lucide-vue-next";
import type { QueuedMessageItem } from "@/types/runtime";
import {
  TooltipContent,
  TooltipPortal,
  TooltipProvider,
  TooltipRoot,
  TooltipTrigger,
} from "reka-ui";

const props = defineProps<{
  messages: QueuedMessageItem[];
}>();

const emit = defineEmits<{
  (event: "steer", id: string): void;
  (event: "remove", id: string): void;
}>();

const isHovered = ref(false);
const isPinnedOpen = ref(false);
const containerRef = ref<HTMLElement | null>(null);
const isExpanded = computed(() => isHovered.value || isPinnedOpen.value);

/** 折叠态：多于 1 条且未 hover/focus/手动展开时，仅 index 0（下一条将执行）完整可见，其余为堆叠边缘。 */
const isCollapsed = computed(() => props.messages.length > 1 && !isExpanded.value);

function handleFocusOut(event: FocusEvent) {
  const nextTarget = event.relatedTarget as Node | null;
  if (!nextTarget || !containerRef.value?.contains(nextTarget)) {
    isHovered.value = false;
    isPinnedOpen.value = false;
  }
}

function rowStyle(index: number): Record<string, string> {
  if (!isCollapsed.value) {
    return {
      "--queue-transform": "translate3d(0, 0, 0) scale(1)",
      "--queue-opacity": "1",
      maxHeight: "6rem",
      marginTop: index > 0 ? "0.5rem" : "0",
      paddingTop: "0.5rem",
      paddingBottom: "0.5rem",
      zIndex: `${props.messages.length - index}`,
      pointerEvents: "auto",
    };
  }

  // 折叠堆叠态：统一保持 CSS position: relative，通过可插值属性与 CSS 变量模拟堆叠边缘沉降（避免 relative <-> absolute 硬切，同时不覆盖 TransitionGroup 过渡类）
  const visualIndex = Math.min(index, 3);
  const offsetY = visualIndex * 5;
  const scale = 1 - visualIndex * 0.025;
  const opacity = index > 2 ? 0 : 1 - visualIndex * 0.15;

  if (index === 0) {
    return {
      "--queue-transform": "translate3d(0, 0, 0) scale(1)",
      "--queue-opacity": "1",
      maxHeight: "6rem",
      marginTop: "0",
      paddingTop: "0.5rem",
      paddingBottom: "0.5rem",
      zIndex: `${props.messages.length}`,
      pointerEvents: "auto",
    };
  }

  return {
    "--queue-transform": `translate3d(0, ${offsetY}px, 0) scale(${scale})`,
    "--queue-opacity": String(opacity),
    maxHeight: "0.55rem",
    marginTop: "-0.55rem",
    paddingTop: "0",
    paddingBottom: "0",
    zIndex: `${props.messages.length - index}`,
    pointerEvents: "none",
  };
}
</script>

<template>
  <TooltipProvider :delay-duration="200">
    <div
      v-if="messages.length > 0"
      ref="containerRef"
      class="queue-container pointer-events-none mx-auto w-full max-w-[46.4rem] px-4 py-2 sm:px-5"
      data-testid="queued-messages-container"
      @mouseenter="isHovered = true"
      @mouseleave="isHovered = false"
      @focusin="isHovered = true"
      @focusout="handleFocusOut"
      @keydown.escape="isPinnedOpen = false; isHovered = false"
    >
      <div class="pointer-events-none relative flex flex-col items-end">
        <!-- 折叠态堆叠数量徽标（n > 1 时展示，可点击/键盘展开） -->
        <button
          v-if="messages.length > 1 && !isExpanded"
          type="button"
          class="pointer-events-auto absolute -bottom-2.5 right-0 z-50 flex h-5 min-w-5 cursor-pointer items-center justify-center rounded-full bg-stone-700 px-1.5 text-[10px] font-semibold text-white shadow-sm transition hover:bg-stone-800 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300"
          data-testid="queue-stack-count"
          :aria-expanded="isExpanded"
          :aria-label="`展开剩余 ${messages.length - 1} 条排队消息`"
          @click="isPinnedOpen = true"
        >
          +{{ messages.length - 1 }}
        </button>
        <button
          v-else-if="messages.length > 1 && isPinnedOpen"
          type="button"
          class="pointer-events-auto mb-1 cursor-pointer rounded-full border border-stone-200/80 bg-white/90 px-2 py-0.5 text-[10px] font-medium text-stone-500 shadow-xs transition hover:bg-stone-100 hover:text-stone-700 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300"
          data-testid="queue-stack-collapse"
          :aria-expanded="true"
          aria-label="收起排队消息"
          @click="isPinnedOpen = false; isHovered = false"
        >
          收起 ({{ messages.length }})
        </button>

        <TransitionGroup
          name="queue-bubble-flow"
          tag="div"
          class="queue-stack-list pointer-events-none relative flex w-full flex-col items-end"
        >
          <div
            v-for="(msg, index) in messages"
            :key="msg.id"
            class="queue-bubble group relative flex max-w-[85%] items-center justify-between gap-3 overflow-hidden rounded-[0.45rem] border border-stone-200/80 bg-stone-100/90 px-3.5 text-[13px] text-stone-700 shadow-sm"
            :data-testid="`queued-message-${index}`"
            :data-expanded="isExpanded ? 'true' : 'false'"
            :style="rowStyle(index)"
          >
            <!-- 内容区：折叠态仅 index 0（下一条将执行）可见，堆叠边缘不展示文本 -->
            <template v-if="isExpanded || index === 0">
              <div class="flex min-w-0 items-center gap-2">
                <span
                  v-if="msg.mode === 'steer'"
                  class="flex items-center gap-1 rounded-full bg-stone-200 px-1.5 py-0.5 text-[10px] font-semibold text-stone-700"
                  title="已设置为插队"
                >
                  <Zap class="h-2.5 w-2.5 fill-current" />
                  插队中
                </span>
                <span
                  v-else
                  class="flex items-center gap-1 rounded-full bg-stone-200/80 px-1.5 py-0.5 text-[10px] font-medium text-stone-600"
                >
                  <Clock class="h-2.5 w-2.5" />
                  #{{ index + 1 }} 排队
                </span>
                <span class="truncate font-normal select-text">{{ msg.content }}</span>
              </div>

              <!-- 右侧操作栏：折叠态仅 index 0 可操作，堆叠边缘不可操作 -->
              <div
                v-if="isExpanded || index === 0"
                class="flex shrink-0 items-center gap-1 opacity-70 transition-opacity group-hover:opacity-100"
              >
                <TooltipRoot :delay-duration="200">
                  <TooltipTrigger as-child>
                    <button
                      class="flex h-6 w-6 items-center justify-center rounded-full bg-stone-200/60 text-stone-600 transition-colors hover:bg-stone-800 hover:text-white"
                      type="button"
                      :data-testid="`queue-steer-btn-${index}`"
                      aria-label="立即插队"
                      @click.stop="emit('steer', msg.id)"
                    >
                      <ArrowUp class="h-3 w-3" />
                    </button>
                  </TooltipTrigger>
                  <TooltipPortal>
                    <TooltipContent side="top" :side-offset="4" class="z-50 overflow-hidden rounded-md border border-stone-200 bg-white px-2.5 py-1 text-[11px] text-stone-700 shadow-sm">
                      立即插队 (优先在当前回合下一步执行)
                    </TooltipContent>
                  </TooltipPortal>
                </TooltipRoot>

                <TooltipRoot :delay-duration="200">
                  <TooltipTrigger as-child>
                    <button
                      class="flex h-6 w-6 items-center justify-center rounded-full bg-stone-200/60 text-stone-500 transition-colors hover:bg-red-50 hover:text-red-600"
                      type="button"
                      :data-testid="`queue-remove-btn-${index}`"
                      aria-label="删除排队"
                      @click.stop="emit('remove', msg.id)"
                    >
                      <Trash2 class="h-3 w-3" />
                    </button>
                  </TooltipTrigger>
                  <TooltipPortal>
                    <TooltipContent side="top" :side-offset="4" class="z-50 overflow-hidden rounded-md border border-stone-200 bg-white px-2.5 py-1 text-[11px] text-stone-700 shadow-sm">
                      删除此条排队消息
                    </TooltipContent>
                  </TooltipPortal>
                </TooltipRoot>
              </div>
            </template>
          </div>
        </TransitionGroup>
      </div>
    </div>
  </TooltipProvider>
</template>

<style scoped>
.queue-bubble {
  position: relative;
  transform: var(--queue-transform, translate3d(0, 0, 0) scale(1));
  opacity: var(--queue-opacity, 1);
  transform-origin: top right;
  transition:
    transform 240ms cubic-bezier(0.22, 1, 0.36, 1),
    opacity 200ms cubic-bezier(0.22, 1, 0.36, 1),
    margin-top 240ms cubic-bezier(0.22, 1, 0.36, 1),
    max-height 240ms cubic-bezier(0.22, 1, 0.36, 1),
    padding-top 240ms cubic-bezier(0.22, 1, 0.36, 1),
    padding-bottom 240ms cubic-bezier(0.22, 1, 0.36, 1);
  will-change: transform, opacity;
}

.queue-bubble-flow-move {
  transition: transform 240ms cubic-bezier(0.22, 1, 0.36, 1);
}

.queue-bubble-flow-enter-active {
  transition:
    opacity 220ms cubic-bezier(0.22, 1, 0.36, 1),
    transform 240ms cubic-bezier(0.22, 1, 0.36, 1);
}

.queue-bubble-flow-leave-active {
  position: absolute;
  right: 0;
  pointer-events: none;
  transition:
    opacity 180ms cubic-bezier(0.4, 0, 1, 1),
    transform 200ms cubic-bezier(0.4, 0, 1, 1);
}

.queue-bubble-flow-enter-from {
  opacity: 0;
  transform: translate3d(0, 8px, 0) scale(0.96);
}

.queue-bubble-flow-leave-to {
  opacity: 0;
  transform: translate3d(0, -6px, 0) scale(0.96);
}

@media (prefers-reduced-motion: reduce) {
  .queue-bubble,
  .queue-bubble-flow-move,
  .queue-bubble-flow-enter-active,
  .queue-bubble-flow-leave-active {
    transition: none !important;
    animation: none !important;
  }

  .queue-bubble-flow-enter-from,
  .queue-bubble-flow-leave-to {
    transform: none !important;
  }
}

:global([data-pds-reduce-motion="true"]) .queue-bubble,
:global([data-pds-reduce-motion="true"]) .queue-bubble-flow-move,
:global([data-pds-reduce-motion="true"]) .queue-bubble-flow-enter-active,
:global([data-pds-reduce-motion="true"]) .queue-bubble-flow-leave-active {
  transition: none !important;
  animation: none !important;
}

:global([data-pds-reduce-motion="true"]) .queue-bubble-flow-enter-from,
:global([data-pds-reduce-motion="true"]) .queue-bubble-flow-leave-to {
  transform: none !important;
}
</style>

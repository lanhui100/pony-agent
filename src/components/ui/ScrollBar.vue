<script setup lang="ts">
import { computed, type HTMLAttributes } from "vue";
import {
  ScrollAreaScrollbar,
  ScrollAreaThumb,
  type ScrollAreaScrollbarProps
} from "reka-ui";
import { cn } from "@/lib/utils";

const props = withDefaults(
  defineProps<{
    class?: HTMLAttributes["class"];
    orientation?: ScrollAreaScrollbarProps["orientation"];
    compact?: boolean;
  }>(),
  {
    orientation: "vertical",
    compact: false
  }
);

const className = computed(() =>
  cn(
    "pointer-events-none flex touch-none select-none transition-opacity duration-150 data-[state=visible]:opacity-100 data-[state=visible]:pointer-events-auto",
    props.compact ? "p-0" : "p-[1px]",
    props.orientation === "vertical" &&
      (props.compact
        ? "h-full w-1.5 border-l border-l-transparent opacity-0"
        : "h-full w-2.5 border-l border-l-transparent opacity-0"),
    props.orientation === "horizontal" &&
      (props.compact
        ? "h-1.5 flex-col border-t border-t-transparent opacity-0"
        : "h-2.5 flex-col border-t border-t-transparent opacity-0"),
    props.class
  )
);
</script>

<template>
  <ScrollAreaScrollbar :orientation="orientation" :class="className">
    <ScrollAreaThumb class="relative flex-1 rounded-full bg-stone-300/90 hover:bg-stone-400/90" />
  </ScrollAreaScrollbar>
</template>

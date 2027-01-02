<script setup lang="ts">
import { onBeforeUnmount, onMounted, ref } from "vue";
import { Copy, Minus, Square, X } from "lucide-vue-next";
import { isTauriAvailable } from "@/lib/tauri";
import { isWebBackendAvailable } from "@/lib/webTransport";

const isMaximized = ref(false);
let unlistenResize: (() => void) | null = null;
let isUnmounted = false;

async function syncMaximizedState() {
  if (!isTauriAvailable() || isWebBackendAvailable()) return;
  try {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    const maximized = await getCurrentWindow().isMaximized();
    if (!isUnmounted) {
      isMaximized.value = maximized;
    }
  } catch {
    // 非桌面环境或窗口不可用时忽略
  }
}

onMounted(async () => {
  if (!isTauriAvailable() || isWebBackendAvailable()) return;
  await syncMaximizedState();
  if (isUnmounted) return;
  try {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    const stop = await getCurrentWindow().onResized(() => {
      void syncMaximizedState();
    });
    if (isUnmounted) {
      stop();
    } else {
      unlistenResize = stop;
    }
  } catch {
    // 忽略监听失败
  }
});

onBeforeUnmount(() => {
  isUnmounted = true;
  if (unlistenResize) {
    unlistenResize();
    unlistenResize = null;
  }
});

async function minimize() {
  if (!isTauriAvailable() || isWebBackendAvailable()) return;
  try {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    await getCurrentWindow().minimize();
  } catch {
    // 忽略窗口操作失败
  }
}

async function toggleMaximize() {
  if (!isTauriAvailable() || isWebBackendAvailable()) return;
  try {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    await getCurrentWindow().toggleMaximize();
    await syncMaximizedState();
  } catch {
    // 忽略窗口操作失败
  }
}

async function closeWindow() {
  if (!isTauriAvailable() || isWebBackendAvailable()) return;
  try {
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    await getCurrentWindow().close();
  } catch {
    // 忽略窗口操作失败
  }
}
</script>

<template>
  <div
    v-if="isTauriAvailable() && !isWebBackendAvailable()"
    class="flex items-center gap-0.5 select-none"
    data-testid="window-controls"
    @mousedown.stop
  >
    <button
      type="button"
      class="inline-flex h-7 w-7 items-center justify-center rounded-md bg-transparent text-stone-500 transition-colors hover:bg-stone-900/[0.06] hover:text-stone-900 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300"
      title="最小化"
      aria-label="最小化"
      @click="minimize"
    >
      <Minus class="h-3.5 w-3.5" />
    </button>
    <button
      type="button"
      class="inline-flex h-7 w-7 items-center justify-center rounded-md bg-transparent text-stone-500 transition-colors hover:bg-stone-900/[0.06] hover:text-stone-900 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300"
      data-testid="window-control-maximize"
      :title="isMaximized ? '还原' : '最大化'"
      :aria-label="isMaximized ? '还原' : '最大化'"
      @click="toggleMaximize"
    >
      <Copy v-if="isMaximized" class="h-3 w-3" />
      <Square v-else class="h-3 w-3" />
    </button>
    <button
      type="button"
      class="inline-flex h-7 w-7 items-center justify-center rounded-md bg-transparent text-stone-500 transition-colors hover:bg-rose-500 hover:text-white focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-rose-400"
      title="关闭"
      aria-label="关闭"
      @click="closeWindow"
    >
      <X class="h-3.5 w-3.5" />
    </button>
  </div>
</template>

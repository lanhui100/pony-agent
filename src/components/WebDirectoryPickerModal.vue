<script setup lang="ts">
import { onBeforeUnmount, onMounted, ref } from "vue";
import { ArrowUp, Folder, Home, RefreshCw, X } from "lucide-vue-next";
import {
  getWebDirectoryPickerState,
  listWebDirectory,
  resolveWebDirectoryPick,
  subscribeWebDirectoryPicker,
  type WebDirectoryPickerRequest,
  type WebFsEntry
} from "@/lib/webFs";
import { subscribeWebAuthState } from "@/lib/webTransport";

const isOpen = ref(false);
const title = ref("选择工作区目录");
const currentPath = ref("");
const pathInput = ref("");
const parentPath = ref<string | null>(null);
const homePath = ref("");
const entries = ref<WebFsEntry[]>([]);
const truncated = ref(false);
const selectedPath = ref<string | null>(null);
const showHidden = ref(false);
const loading = ref(false);
const errorMsg = ref<string | null>(null);

let loadSeq = 0;
let unsubscribePicker: (() => void) | null = null;
let unsubscribeAuth: (() => void) | null = null;

async function loadDirectory(targetPath?: string) {
  const seq = ++loadSeq;
  loading.value = true;
  errorMsg.value = null;
  try {
    const res = await listWebDirectory(targetPath, {
      showHidden: showHidden.value,
      dirsOnly: true
    });
    if (seq !== loadSeq) return;
    currentPath.value = res.current_path;
    pathInput.value = res.current_path;
    parentPath.value = res.parent_path;
    homePath.value = res.home_path;
    entries.value = res.entries.filter((e) => e.is_dir);
    truncated.value = res.truncated;
    selectedPath.value = null;
  } catch (err) {
    if (seq !== loadSeq) return;
    errorMsg.value = err instanceof Error ? err.message : String(err);
  } finally {
    if (seq === loadSeq) {
      loading.value = false;
    }
  }
}

function applyPickerState(req: WebDirectoryPickerRequest) {
  isOpen.value = req.open;
  title.value = req.title;
  if (req.open) {
    selectedPath.value = null;
    errorMsg.value = null;
    void loadDirectory(req.defaultPath);
  } else {
    loadSeq += 1;
    loading.value = false;
  }
}

function handleGoToPath() {
  void loadDirectory(pathInput.value.trim());
}

function handleUp() {
  if (!parentPath.value || loading.value) return;
  void loadDirectory(parentPath.value);
}

function handleHome() {
  if (!homePath.value || loading.value) return;
  void loadDirectory(homePath.value);
}

function handleRefresh() {
  if (loading.value) return;
  void loadDirectory(currentPath.value || pathInput.value.trim() || undefined);
}

function handleToggleHidden() {
  showHidden.value = !showHidden.value;
  void loadDirectory(currentPath.value || pathInput.value.trim() || undefined);
}

function handleSelectConfirm() {
  const chosen = selectedPath.value || currentPath.value;
  if (!chosen || loading.value) return;
  resolveWebDirectoryPick(chosen);
}

function handleCancel() {
  resolveWebDirectoryPick(null);
}

function handleKeydown(event: KeyboardEvent) {
  if (!isOpen.value) return;
  if (event.key === "Escape") {
    event.preventDefault();
    handleCancel();
  }
}

onMounted(() => {
  applyPickerState(getWebDirectoryPickerState());
  unsubscribePicker = subscribeWebDirectoryPicker(applyPickerState);
  unsubscribeAuth = subscribeWebAuthState((state) => {
    if (isOpen.value && state.status === "unauthenticated") {
      resolveWebDirectoryPick(null);
    }
  });
  window.addEventListener("keydown", handleKeydown);
});

onBeforeUnmount(() => {
  loadSeq += 1;
  if (isOpen.value) {
    resolveWebDirectoryPick(null);
  }
  unsubscribePicker?.();
  unsubscribePicker = null;
  unsubscribeAuth?.();
  unsubscribeAuth = null;
  window.removeEventListener("keydown", handleKeydown);
});
</script>

<template>
  <div
    v-if="isOpen"
    data-testid="web-dir-picker-modal"
    class="fixed inset-0 z-50 flex items-center justify-center bg-black/55 backdrop-blur-sm p-4"
    @click.self="handleCancel"
  >
    <div
      class="w-full max-w-lg rounded-xl border border-neutral-200 dark:border-neutral-800 bg-white dark:bg-neutral-900 p-5 shadow-xl space-y-3"
    >
      <div class="flex items-center justify-between">
        <h2 class="text-base font-semibold text-neutral-900 dark:text-neutral-100">
          {{ title }}
        </h2>
        <button
          type="button"
          class="p-1 rounded-md text-neutral-500 hover:bg-neutral-100 dark:hover:bg-neutral-800"
          aria-label="关闭"
          @click="handleCancel"
        >
          <X class="w-4 h-4" />
        </button>
      </div>

      <form class="flex items-center gap-2" @submit.prevent="handleGoToPath">
        <button
          type="button"
          class="p-2 rounded-lg border border-neutral-300 dark:border-neutral-700 text-neutral-700 dark:text-neutral-200 hover:bg-neutral-100 dark:hover:bg-neutral-800 disabled:opacity-40"
          :disabled="!parentPath || loading"
          title="上一级目录"
          @click="handleUp"
        >
          <ArrowUp class="w-4 h-4" />
        </button>
        <button
          type="button"
          class="p-2 rounded-lg border border-neutral-300 dark:border-neutral-700 text-neutral-700 dark:text-neutral-200 hover:bg-neutral-100 dark:hover:bg-neutral-800 disabled:opacity-40"
          :disabled="!homePath || loading"
          title="主目录"
          @click="handleHome"
        >
          <Home class="w-4 h-4" />
        </button>
        <input
          v-model="pathInput"
          type="text"
          autocomplete="off"
          spellcheck="false"
          placeholder="输入服务器目录路径..."
          class="flex-1 min-w-0 rounded-lg border border-neutral-300 dark:border-neutral-700 bg-transparent px-3 py-1.5 text-sm text-neutral-900 dark:text-neutral-100 focus:outline-none focus:ring-2 focus:ring-blue-500"
        />
        <button
          type="submit"
          :disabled="loading"
          class="rounded-lg border border-neutral-300 dark:border-neutral-700 px-3 py-1.5 text-xs font-medium text-neutral-700 dark:text-neutral-200 hover:bg-neutral-100 dark:hover:bg-neutral-800 disabled:opacity-40"
        >
          前往
        </button>
        <button
          type="button"
          :disabled="loading"
          class="p-2 rounded-lg border border-neutral-300 dark:border-neutral-700 text-neutral-700 dark:text-neutral-200 hover:bg-neutral-100 dark:hover:bg-neutral-800 disabled:opacity-40"
          title="刷新"
          @click="handleRefresh"
        >
          <RefreshCw class="w-4 h-4" :class="{ 'animate-spin': loading }" />
        </button>
      </form>

      <div class="flex items-center justify-between text-xs text-neutral-500 dark:text-neutral-400">
        <label class="inline-flex items-center gap-1.5 cursor-pointer select-none">
          <input
            type="checkbox"
            :checked="showHidden"
            class="rounded border-neutral-300 dark:border-neutral-700"
            @change="handleToggleHidden"
          />
          <span>显示隐藏目录</span>
        </label>
        <span v-if="truncated" class="text-amber-600 dark:text-amber-400">
          仅显示前 500 项，请直接输入子路径
        </span>
      </div>

      <p v-if="errorMsg" class="text-xs text-red-600 dark:text-red-400 break-words">
        {{ errorMsg }}
      </p>

      <div
        class="max-h-72 min-h-[160px] overflow-y-auto rounded-lg border border-neutral-200 dark:border-neutral-800 divide-y divide-neutral-100 dark:divide-neutral-800/70"
      >
        <div
          v-if="loading"
          class="py-10 text-center text-xs text-neutral-500 dark:text-neutral-400"
        >
          加载目录中...
        </div>
        <div
          v-else-if="entries.length === 0"
          class="py-10 text-center text-xs text-neutral-500 dark:text-neutral-400"
        >
          此目录下没有子文件夹
        </div>
        <button
          v-for="entry in entries"
          v-else
          :key="entry.path"
          type="button"
          class="w-full flex items-center gap-2.5 px-3 py-2 text-left text-sm transition-colors"
          :class="
            selectedPath === entry.path
              ? 'bg-blue-50 dark:bg-blue-950/60 text-blue-700 dark:text-blue-300'
              : 'text-neutral-800 dark:text-neutral-200 hover:bg-neutral-50 dark:hover:bg-neutral-800/60'
          "
          @click="selectedPath = entry.path"
          @dblclick="loadDirectory(entry.path)"
        >
          <Folder class="w-4 h-4 shrink-0 text-amber-500" />
          <span class="truncate flex-1">{{ entry.name }}</span>
          <span
            v-if="entry.is_symlink"
            class="text-[11px] text-neutral-400 dark:text-neutral-500 shrink-0"
          >
            link
          </span>
        </button>
      </div>

      <div class="flex items-center justify-between gap-2 pt-1">
        <span
          class="text-xs text-neutral-500 dark:text-neutral-400 truncate flex-1"
          :title="selectedPath || currentPath"
        >
          {{ selectedPath || currentPath || "未选择目录" }}
        </span>
        <div class="flex items-center gap-2 shrink-0">
          <button
            type="button"
            class="rounded-lg border border-neutral-300 dark:border-neutral-700 px-3 py-1.5 text-sm text-neutral-700 dark:text-neutral-200 hover:bg-neutral-100 dark:hover:bg-neutral-800"
            @click="handleCancel"
          >
            取消
          </button>
          <button
            type="button"
            :disabled="loading || !(selectedPath || currentPath)"
            class="rounded-lg bg-blue-600 hover:bg-blue-700 disabled:opacity-60 text-white text-sm font-medium px-4 py-1.5 transition-colors"
            @click="handleSelectConfirm"
          >
            选择此目录
          </button>
        </div>
      </div>
    </div>
  </div>
</template>

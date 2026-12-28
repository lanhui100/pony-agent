<script setup lang="ts">
import { ref } from "vue";
import { exchangeLaunchToken } from "@/lib/webTransport";

const props = defineProps<{
  error?: string | null;
}>();

const emit = defineEmits<{
  (e: "authenticated"): void;
}>();

const tokenInput = ref("");
const submitting = ref(false);
const localError = ref<string | null>(null);

async function handleSubmit() {
  const trimmed = tokenInput.value.trim();
  if (!trimmed) {
    localError.value = "请输入启动令牌（Launch Token）";
    return;
  }
  submitting.value = true;
  localError.value = null;
  try {
    await exchangeLaunchToken(trimmed);
    tokenInput.value = "";
    emit("authenticated");
  } catch (err) {
    localError.value = err instanceof Error ? err.message : String(err);
  } finally {
    submitting.value = false;
  }
}
</script>

<template>
  <div
    data-testid="web-auth-prompt"
    class="fixed inset-0 z-50 flex items-center justify-center bg-black/55 backdrop-blur-sm p-4"
  >
    <form
      class="w-full max-w-md rounded-xl border border-neutral-200 dark:border-neutral-800 bg-white dark:bg-neutral-900 p-6 shadow-xl space-y-4"
      @submit.prevent="handleSubmit"
    >
      <div class="space-y-1">
        <h2 class="text-lg font-semibold text-neutral-900 dark:text-neutral-100">
          连接到 Pony Agent
        </h2>
        <p class="text-xs text-neutral-500 dark:text-neutral-400">
          请输入终端启动 <code class="font-mono">pony web</code> 时打印的访问令牌（Launch Token）。
        </p>
      </div>

      <div class="space-y-1.5">
        <label class="block text-xs font-medium text-neutral-700 dark:text-neutral-300">
          访问令牌
        </label>
        <input
          v-model="tokenInput"
          type="password"
          autocomplete="off"
          placeholder="粘贴 64 位访问令牌"
          class="w-full rounded-lg border border-neutral-300 dark:border-neutral-700 bg-transparent px-3 py-2 text-sm font-mono focus:outline-none focus:ring-2 focus:ring-blue-500"
          :disabled="submitting"
        />
      </div>

      <p
        v-if="localError || props.error"
        class="text-xs text-red-600 dark:text-red-400"
      >
        {{ localError || props.error }}
      </p>

      <button
        type="submit"
        :disabled="submitting"
        class="w-full rounded-lg bg-blue-600 hover:bg-blue-700 disabled:opacity-60 text-white text-sm font-medium py-2 transition-colors"
      >
        {{ submitting ? "验证中..." : "解锁并连接" }}
      </button>
    </form>
  </div>
</template>

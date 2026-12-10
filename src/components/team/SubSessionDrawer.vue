<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { RefreshCw, X, Bot, Users, AlertCircle, Wrench } from "lucide-vue-next";
import { isTauriAvailable } from "@/lib/tauri";
import { useTeamStore } from "@/stores/team";
import type { MessageStateEntry, SessionRuntimeView, TurnHistoryMessage } from "@/types/runtime";
import type { ActiveSubSessionTarget } from "@/stores/team";

const props = defineProps<{
  target: ActiveSubSessionTarget | null;
}>();

const emit = defineEmits<{
  close: [];
}>();

interface DisplayMessage {
  id: string;
  role: string;
  content: string;
  reasoning?: string | null;
  toolName?: string | null;
  detail?: string | null;
  errorDetail?: string | null;
  status?: string | null;
}

const teamStore = useTeamStore();
const loading = ref(false);
const errorMessage = ref<string | null>(null);
const messages = ref<DisplayMessage[]>([]);
const lastUpdatedMs = ref<number | null>(null);

const POLL_INTERVAL_MS = 2_000;
let pollTimer: ReturnType<typeof setInterval> | null = null;
let requestSeq = 0;

function isStatusRunning(status?: string | null): boolean {
  const s = status?.toLowerCase() ?? "";
  return s === "running" || s === "waiting_approval" || s === "provisioning" || s === "active";
}

const isRunning = computed(() => isStatusRunning(props.target?.status));

const kindLabel = computed(() => (props.target?.kind === "subagent" ? "子智能体" : "团队成员"));

function statusLabel(status?: string | null): string {
  switch ((status ?? "").toLowerCase()) {
    case "running":
      return "运行中";
    case "active":
      return "活跃";
    case "provisioning":
      return "启动中";
    case "waiting_approval":
      return "等待审批";
    case "completed":
      return "已完成";
    case "failed":
      return "失败";
    case "inactive":
      return "已空闲";
    default:
      return status || "未知";
  }
}

function summarizeToolOutput(msg: DisplayMessage): string {
  if (msg.detail) {
    const firstLine = msg.detail.split(/\r?\n/).map((l) => l.trim()).find(Boolean) ?? "";
    if (firstLine && firstLine !== "参数" && firstLine !== "结果" && !firstLine.startsWith("{")) {
      return firstLine.length > 120 ? `${firstLine.slice(0, 120)}…` : firstLine;
    }
  }
  const raw = msg.content.trim();
  if (!raw) return "";
  try {
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    const ok = parsed.ok === false ? "失败" : "完成";
    const result = parsed.result as Record<string, unknown> | undefined;
    if (result && typeof result.subject === "string" && typeof result.status === "string") {
      return `${result.subject}（${result.status}）`;
    }
    if (result && typeof result.delivered === "boolean") {
      return result.delivered ? "消息已入队投递" : "消息未投递";
    }
    return `执行${ok}`;
  } catch {
    return raw.length > 120 ? `${raw.slice(0, 120)}…` : raw;
  }
}

function normalizeMessages(view: SessionRuntimeView | null | undefined): DisplayMessage[] {
  if (!view) return [];
  const stateEntries: MessageStateEntry[] = view.messageState?.messages ?? [];
  if (stateEntries.length > 0) {
    // 后端 project_message_state 按 [user, assistant, tool...] 投影每轮；
    // 抽屉线性渲染需按真实执行时序重排为 [user, tool..., assistant]。
    const ordered: MessageStateEntry[] = [];
    let i = 0;
    while (i < stateEntries.length) {
      const current = stateEntries[i];
      if (current.role === "assistant") {
        const tools: MessageStateEntry[] = [];
        let j = i + 1;
        while (
          j < stateEntries.length &&
          stateEntries[j].role === "tool" &&
          (!current.turnId || !stateEntries[j].turnId || stateEntries[j].turnId === current.turnId)
        ) {
          tools.push(stateEntries[j]);
          j += 1;
        }
        ordered.push(...tools, current);
        i = j;
      } else {
        ordered.push(current);
        i += 1;
      }
    }
    return ordered.map((entry, idx) => ({
      id: entry.messageId || `msg-${idx}`,
      role: entry.role,
      content: entry.content ?? "",
      reasoning: entry.reasoningContent ?? null,
      toolName: entry.displayNameZh || entry.toolName || entry.canonicalToolName || null,
      detail: entry.detail ?? null,
      errorDetail: entry.errorDetail ?? null,
      status: entry.status ?? null,
    }));
  }
  const history: TurnHistoryMessage[] = view.session?.history ?? [];
  return history.map((entry, idx) => ({
    id: entry.turnId ? `${entry.turnId}-${idx}` : `hist-${idx}`,
    role: entry.role,
    content: entry.content ?? "",
    reasoning: entry.reasoningContent ?? null,
    status: entry.status ?? null,
  }));
}

async function fetchSessionView(isSilent = false): Promise<void> {
  const current = props.target;
  if (!current?.sessionId) return;
  const seq = ++requestSeq;
  if (!isSilent) {
    loading.value = true;
  }
  errorMessage.value = null;

  if (!isTauriAvailable()) {
    loading.value = false;
    errorMessage.value = "浏览器预览模式暂不支持加载子会话历史。";
    return;
  }

  try {
    const view = await teamStore.fetchSubSessionView(current.sessionId);
    if (seq !== requestSeq) return;
    if (!view) {
      errorMessage.value = `该会话暂不可由宿主会话存储加载（${current.sessionId}）。`;
      messages.value = [];
      return;
    }
    messages.value = normalizeMessages(view);
    lastUpdatedMs.value = Date.now();
  } catch (err) {
    if (seq !== requestSeq) return;
    errorMessage.value = `无法加载子会话（${current.sessionId}）：${String(err)}`;
    messages.value = [];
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
  if (props.target?.sessionId && isRunning.value && isTauriAvailable()) {
    pollTimer = setInterval(() => {
      void fetchSessionView(true);
    }, POLL_INTERVAL_MS);
  }
}

function handleKeydown(event: KeyboardEvent) {
  if (event.key === "Escape" && props.target) {
    emit("close");
  }
}

function roleLabel(role: string): string {
  switch (role) {
    case "user":
      return "指令";
    case "assistant":
      return "助手";
    case "tool":
      return "工具";
    default:
      return role;
  }
}

watch(
  () => [props.target?.sessionId, props.target?.status] as const,
  (nextVal, prevVal) => {
    const nextSessionId = nextVal[0];
    const nextStatus = nextVal[1];
    const prevSessionId = prevVal?.[0];
    const prevStatus = prevVal?.[1];
    if (!nextSessionId) {
      requestSeq += 1;
      stopPolling();
      messages.value = [];
      errorMessage.value = null;
      return;
    }
    if (nextSessionId !== prevSessionId) {
      messages.value = [];
      errorMessage.value = null;
      void fetchSessionView(false);
    } else if (isStatusRunning(prevStatus) && !isStatusRunning(nextStatus)) {
      // 运行态切换至终态时补拉最后一次，避免遗漏结束前 2 秒内产出的最终消息。
      void fetchSessionView(true);
    }
    syncPolling();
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
      v-if="target"
      class="fixed inset-0 z-50 flex justify-end bg-stone-900/25 backdrop-blur-[1px]"
      data-testid="subsession-drawer-backdrop"
      @click.self="emit('close')"
    >
      <aside
        class="flex h-full w-full max-w-[540px] flex-col border-l border-stone-200 bg-[#fbf8f3] shadow-xl"
        data-testid="subsession-drawer"
        role="dialog"
        aria-modal="true"
        :aria-label="target.title"
      >
        <!-- Header -->
        <header class="flex items-start justify-between gap-3 border-b border-stone-200/80 bg-white/80 px-4 py-3">
          <div class="min-w-0 flex-1">
            <div class="flex items-center gap-2">
              <Bot v-if="target.kind === 'subagent'" class="h-4 w-4 shrink-0 text-amber-600" />
              <Users v-else class="h-4 w-4 shrink-0 text-emerald-600" />
              <h2 class="truncate text-sm font-medium text-stone-800" data-testid="subsession-drawer-title">
                {{ target.title }}
              </h2>
              <span class="shrink-0 rounded-full bg-stone-100 px-2 py-0.5 text-[10px] text-stone-500">
                {{ kindLabel }}
              </span>
              <span
                class="shrink-0 rounded-full px-2 py-0.5 text-[10px]"
                :class="isRunning ? 'bg-emerald-50 text-emerald-700' : target.status === 'failed' ? 'bg-rose-50 text-rose-700' : 'bg-stone-100 text-stone-600'"
                data-testid="subsession-drawer-status"
              >
                {{ statusLabel(target.status) }}
              </span>
            </div>
            <p class="mt-1 truncate font-mono text-[10px] text-stone-400" data-testid="subsession-drawer-id">
              {{ target.sessionId }} · 只读视图
            </p>
          </div>

          <div class="flex shrink-0 items-center gap-1">
            <button
              type="button"
              class="inline-flex h-7 w-7 items-center justify-center rounded-md text-stone-500 transition hover:bg-stone-100 hover:text-stone-800"
              title="刷新会话"
              data-testid="subsession-drawer-refresh"
              @click="void fetchSessionView(false)"
            >
              <RefreshCw class="h-3.5 w-3.5" :class="{ 'animate-spin': loading }" />
            </button>
            <button
              type="button"
              class="inline-flex h-7 w-7 items-center justify-center rounded-md text-stone-500 transition hover:bg-stone-100 hover:text-stone-800"
              title="关闭 (Esc)"
              data-testid="subsession-drawer-close"
              @click="emit('close')"
            >
              <X class="h-4 w-4" />
            </button>
          </div>
        </header>

        <!-- Body -->
        <div class="min-h-0 flex-1 overflow-y-auto px-4 py-3 space-y-3">
          <div
            v-if="loading && messages.length === 0"
            class="rounded-lg border border-stone-200/70 bg-white/70 px-3 py-4 text-center text-xs text-stone-500"
            data-testid="subsession-drawer-loading"
          >
            正在加载子会话记录…
          </div>

          <div
            v-else-if="errorMessage"
            class="flex items-start gap-2 rounded-lg border border-rose-200 bg-rose-50/70 px-3 py-2.5 text-xs text-rose-700"
            data-testid="subsession-drawer-error"
          >
            <AlertCircle class="mt-0.5 h-4 w-4 shrink-0" />
            <div class="min-w-0 break-words">{{ errorMessage }}</div>
          </div>

          <div
            v-else-if="messages.length === 0"
            class="rounded-lg border border-stone-200/70 bg-white/70 px-3 py-4 text-center text-xs text-stone-400"
            data-testid="subsession-drawer-empty"
          >
            当前会话尚未产生可展示的消息记录（若队友运行在独立存储中，宿主侧暂不可读取）。
          </div>

          <div v-else class="space-y-2.5" data-testid="subsession-drawer-messages">
            <article
              v-for="msg in messages"
              :key="msg.id"
              class="rounded-lg border px-3 py-2 text-xs leading-5"
              :class="
                msg.role === 'user'
                  ? 'border-amber-200/70 bg-amber-50/50 text-stone-800'
                  : msg.role === 'tool'
                    ? 'border-stone-200/70 bg-stone-50/90 text-stone-600'
                    : 'border-stone-200/80 bg-white text-stone-800'
              "
              data-testid="subsession-drawer-message"
            >
              <div class="mb-1 flex items-center gap-1.5 text-[10px] font-medium uppercase tracking-wide text-stone-400">
                <Wrench v-if="msg.role === 'tool'" class="h-3 w-3 text-stone-400" />
                <span>{{ roleLabel(msg.role) }}</span>
                <span v-if="msg.toolName" class="normal-case text-stone-600">· {{ msg.toolName }}</span>
                <span v-if="msg.status === 'error'" class="text-rose-500">· 失败</span>
              </div>

              <details v-if="msg.reasoning" class="mb-1.5 rounded bg-stone-100/70 px-2 py-1 text-[11px] text-stone-500">
                <summary class="cursor-pointer select-none text-[10px] text-stone-400">思考过程</summary>
                <pre class="mt-1 whitespace-pre-wrap break-words font-sans">{{ msg.reasoning }}</pre>
              </details>

              <template v-if="msg.role === 'tool'">
                <div class="whitespace-pre-wrap break-words text-[11px] text-stone-700">
                  {{ summarizeToolOutput(msg) }}
                </div>
                <details
                  v-if="msg.detail || msg.content"
                  class="mt-1.5 rounded bg-stone-100/70 px-2 py-1 text-[10px] text-stone-500"
                >
                  <summary class="cursor-pointer select-none text-stone-400">查看工具详情</summary>
                  <pre class="mt-1 max-h-48 overflow-auto whitespace-pre-wrap break-words font-mono text-[10px]">{{ msg.detail || msg.content }}</pre>
                </details>
              </template>
              <div v-else-if="msg.content" class="whitespace-pre-wrap break-words">{{ msg.content }}</div>
              <div v-else-if="msg.detail" class="whitespace-pre-wrap break-words font-mono text-[11px] text-stone-500">
                {{ msg.detail }}
              </div>
              <div v-if="msg.errorDetail" class="mt-1 whitespace-pre-wrap break-words text-[11px] text-rose-600">
                {{ msg.errorDetail }}
              </div>
            </article>
          </div>
        </div>
      </aside>
    </div>
  </Teleport>
</template>

<script setup lang="ts">
// PA-三级树：侧边栏单一树（「工作区」一级标题行不可折叠 → 工作区二级（支持折叠/展开归属会话）→ 会话三级；
// 默认/无归属会话无组头平铺置顶；瞬态"新对话"按显式创建目标钉顶归属）。
// 规格：openspec workspace-sidebar-tree delta；裁决与文案见 design/sidebar-copy。
import { computed, onBeforeUnmount, onMounted, reactive, ref } from "vue";
import { storeToRefs } from "pinia";
import {
  Archive,
  ArchiveRestore,
  ChevronRight,
  Ellipsis,
  Folder,
  FolderOpen,
  FolderPlus,
  PanelLeft,
  PanelLeftClose,
  Pencil,
  Plus,
  Settings,
  Trash2
} from "lucide-vue-next";
import PonyBrandIcon from "@/components/PonyBrandIcon.vue";
import ScrollArea from "@/components/ui/ScrollArea.vue";
import DropdownMenu from "@/components/ui/DropdownMenu.vue";
import type { DropdownMenuItemSpec } from "@/components/ui/DropdownMenu.vue";
import ConfirmPopover from "@/components/ui/ConfirmPopover.vue";
import Tooltip from "@/components/ui/Tooltip.vue";
import SessionRow from "@/components/HomeSessionSidebarRow.vue";
import { TooltipProvider } from "reka-ui";
import { useRuntimeStore } from "@/stores/runtime";
import { useUpdateStore } from "@/stores/update";
import { deriveSidebarTree, isVisibleSession } from "@/lib/runtime/sidebar-groups";
import { SIDEBAR_COPY, formatSidebarCopy } from "@/lib/runtime/sidebar-copy";
import { isImeComposingEvent } from "@/lib/ime";
import { DEFAULT_WORKSPACE_ID } from "@/lib/runtime/workspace-constants";
import { isTauriAvailable } from "@/lib/tauri";
import { getWebAuthState, subscribeWebAuthState } from "@/lib/webTransport";
import { pickExistingDirectory } from "@/lib/runtime/workspace-api";
import type { SidebarNavigationPage } from "@/types/config";
import type { ChatMessage, SessionOverview } from "@/types/runtime";

const SESSION_SIDEBAR_STORAGE_KEY = "pony-agent.session-sidebar-collapsed.v1";
const WORKSPACE_COLLAPSED_STORAGE_KEY = "pony-agent.session-sidebar-workspace-groups-collapsed.v1";
/** 分区预览上限（平铺区与每个工作区组各自生效；全局"显示全部"解除）。 */
const PARTITION_PREVIEW_LIMIT = 5;

const props = withDefaults(
  defineProps<{
    currentPage?: SidebarNavigationPage | null;
    forceCollapsed?: boolean;
  }>(),
  {
    currentPage: "home",
    forceCollapsed: false
  }
);

const emit = defineEmits<{
  (event: "navigate", page: SidebarNavigationPage): void;
}>();

const runtimeStore = useRuntimeStore();
const updateStore = useUpdateStore();
const {
  isSubmitting,
  messages,
  sessionId,
  sessionList,
  sessionOperation,
  sessionWorkspaceId,
  workspaceList
} = storeToRefs(runtimeStore);

const collapsed = ref(loadStoredBoolean(SESSION_SIDEBAR_STORAGE_KEY, false));
const webAuthStatus = ref(getWebAuthState().status);
const isTauriRuntime = computed(
  () => isTauriAvailable() || webAuthStatus.value === "authenticated"
);
let unsubscribeWebAuth: (() => void) | null = null;

onMounted(() => {
  unsubscribeWebAuth = subscribeWebAuthState((state) => {
    const prev = webAuthStatus.value;
    webAuthStatus.value = state.status;
    if (prev !== "authenticated" && state.status === "authenticated") {
      void runtimeStore.loadWorkspaces(true);
    }
  });
  const latestStatus = getWebAuthState().status;
  const transitionedBeforeMount =
    webAuthStatus.value !== "authenticated" && latestStatus === "authenticated";
  webAuthStatus.value = latestStatus;
  void runtimeStore.loadWorkspaces(transitionedBeforeMount);
});

onBeforeUnmount(() => {
  unsubscribeWebAuth?.();
  unsubscribeWebAuth = null;
});

// ── 受控确认（单例状态，per-target 弹层实例锚定行容器） ───────────────────
type ConfirmKind = "workspace-delete" | "session-archive" | "session-delete";
interface ConfirmTarget {
  key: string;
  kind: ConfirmKind;
  title: string;
  count?: number;
  /** 归档/删除会话的目标 id（行匹配用，避免同名标题歧义）。 */
  sessionId?: string;
  /** 删除工作区的目标 id。 */
  workspaceId?: string;
}
const confirmTarget = ref<ConfirmTarget | null>(null);
const confirmState = reactive({ loading: false, error: "" });
/** 契约③：飞行中取消后到达的失败，经行内一次性提示呈现（6s 自动清除）。 */
const rowNotice = ref<{ key: string; message: string } | null>(null);
let rowNoticeTimer: number | undefined;

function openConfirm(target: ConfirmTarget) {
  // 飞行中禁止叠开其他确认（防跨目标状态污染）。
  if (confirmState.loading) return;
  confirmTarget.value = target;
  confirmState.loading = false;
  confirmState.error = "";
}
function closeConfirm() {
  confirmTarget.value = null;
  confirmState.error = "";
}

// ── 行内重命名 ────────────────────────────────────────────────────────────
const renamingKey = ref<string | null>(null);
const renameDraft = ref("");
const renameError = ref("");
const renamingBusy = ref(false);

function startRename(key: string, currentName: string) {
  renamingKey.value = key;
  renameDraft.value = currentName;
  renameError.value = "";
}
function cancelRename() {
  renamingKey.value = null;
  renameError.value = "";
}

/** IME 组合态（选词确认）回车不得提交重命名。 */
function submitRenameOnEnter(event: KeyboardEvent) {
  if (isImeComposingEvent(event)) return;
  submitRename();
}

async function submitRename() {
  if (!renamingKey.value || renamingBusy.value) return;
  const draft = renameDraft.value.trim();
  if (!draft) {
    renameError.value = SIDEBAR_COPY.renameEmptyError;
    return;
  }
  if ([...draft].length > 64) {
    renameError.value = SIDEBAR_COPY.renameTooLongError;
    return;
  }
  renamingBusy.value = true;
  try {
    if (renamingKey.value.startsWith("ws:")) {
      const id = renamingKey.value.slice(3);
      if (workspaceList.value.some((w) => w.id !== id && w.name === draft)) {
        renameError.value = SIDEBAR_COPY.renameDuplicateWorkspaceError;
        return;
      }
      const result = await runtimeStore.renameWorkspace(id, draft);
      if (!result.ok) {
        renameError.value = result.error ?? "重命名失败";
        return;
      }
    } else {
      const result = await runtimeStore.renameSession(renamingKey.value.slice(2), draft);
      if (!result.ok) {
        renameError.value = result.error ?? "重命名失败";
        return;
      }
    }
    cancelRename();
  } finally {
    renamingBusy.value = false;
  }
}

// ── 添加/打开工作区：单一入口即选即建 ────────────────────────────────────
// FolderPlus 打开系统文件夹选择弹窗（Windows 原生弹窗内可直接「新建文件夹」，
// 亦可选择既有目录）；选中即以 basename 命名注册，无需二次确认表单。
const workspaceError = ref("");
let workspaceErrorTimer: number | undefined;

function flashWorkspaceError(message: string) {
  workspaceError.value = message;
  if (workspaceErrorTimer !== undefined) window.clearTimeout(workspaceErrorTimer);
  workspaceErrorTimer = window.setTimeout(() => {
    workspaceError.value = "";
  }, 6000);
}

async function openAddWorkspaceFlow() {
  try {
    const picked = await pickExistingDirectory();
    if (!picked) return; // 取消 ≠ 失败
    const base = picked.replace(/[/\\]+$/, "").split(/[/\\]/).pop() ?? "";
    if (!base) {
      flashWorkspaceError(SIDEBAR_COPY.renameEmptyError);
      return;
    }
    // 与既有工作区重名等后端拒绝 → 文案原样透传到标题行下方提示
    const result = await runtimeStore.createNewWorkspace(base, picked);
    if (!result.ok) {
      flashWorkspaceError(result.error ?? "创建失败");
    } else if (result.record) {
      // 若当前为尚未发送消息的空白对话，将其归属自动定向到刚添加的新工作区
      if (!hasPersistableCurrentSession.value) {
        void runtimeStore.createSession(result.record.id);
      }
    }
  } catch (error) {
    flashWorkspaceError(`添加工作区失败：${String(error)}`);
  }
}
// ── 树派生 ───────────────────────────────────────────────────────────────
const hasPersistableCurrentSession = computed(() => hasPersistableMessages(messages.value));
const hasVisibleCurrentSession = computed(() =>
  sessionList.value.some((session) => session.conversationId === sessionId.value)
);

const transientEntry = computed<SessionOverview | null>(() => {
  // 主路径：createSession 会把瞬态条目注入 sessionList（updatedAtMs=0）——
  // 识别为"未落盘的当前行"，从 sessions 输入中摘出、改走钉顶参数，
  // 否则排序会把它沉底（P1-2 回归）。
  const provisional = provisionalRow.value;
  if (provisional) return provisional;
  return hasVisibleCurrentSession.value ? null : synthesizedTransient();
});

const provisionalRow = computed<SessionOverview | null>(() => {
  const row = sessionList.value.find(
    (session) => session.conversationId === sessionId.value
  );
  if (!row) return null;
  // 无论是初始双 0 瞬态，还是正在进行中/未生成更多轮次的当前活跃会话，只要 updatedAtMs 为 0 或处于运行/提交中，均视为 provisional 保持钉顶
  if (row.updatedAtMs === 0 || isRunning(row)) {
    return row;
  }
  return null;
});

function synthesizedTransient(): SessionOverview | null {
  if (hasVisibleCurrentSession.value) return null;
  return {
    conversationId: sessionId.value,
    title: "新对话",
    summary: "发送第一条消息后保存到历史",
    turnCount: 0,
    lastReferencedFile: null,
    updatedAtMs: 0,
    workspaceId: sessionWorkspaceId.value === DEFAULT_WORKSPACE_ID ? null : sessionWorkspaceId.value
  };
}

const showArchivedSessions = ref(false);

const tree = computed(() =>
  deriveSidebarTree(
    sessionList.value.filter(
      (session) => isVisibleSession(session, showArchivedSessions.value) && session !== provisionalRow.value
    ),
    workspaceList.value,
    transientEntry.value
      ? { target: sessionWorkspaceId.value, overview: transientEntry.value }
      : undefined,
    showArchivedSessions.value
  )
);

const showAllPartitions = ref(false);
const hasHiddenSessions = computed(
  () =>
    tree.value.flatZone.length > PARTITION_PREVIEW_LIMIT
    || tree.value.workspaces.some((g) => g.sessions.length > PARTITION_PREVIEW_LIMIT)
);
function partitionPreview(sessions: readonly SessionOverview[]): readonly SessionOverview[] {
  return showAllPartitions.value ? sessions : sessions.slice(0, PARTITION_PREVIEW_LIMIT);
}

function sessionHeadline(session: SessionOverview) {
  return session.title?.trim() || session.summary?.trim() || session.conversationId;
}

// ── 建会话入口（裁决①：显式目标） ────────────────────────────────────────
function createNewSession() {
  if (props.currentPage !== "home") navigate("home");
  void runtimeStore.createSession(DEFAULT_WORKSPACE_ID);
}
function createSessionInWorkspace(workspaceId: string) {
  if (props.currentPage !== "home") navigate("home");
  if (collapsedWorkspaces.value.has(workspaceId)) {
    const next = new Set(collapsedWorkspaces.value);
    next.delete(workspaceId);
    collapsedWorkspaces.value = next;
    saveCollapsedWorkspaces(next);
  }
  void runtimeStore.createSession(workspaceId);
}

// ── 会话守卫与菜单 ────────────────────────────────────────────────────────
function isTransientSession(session: SessionOverview) {
  return session.conversationId === sessionId.value && !hasVisibleCurrentSession.value;
}
function isRunning(session: SessionOverview) {
  return runtimeStore.isSessionRunning(session.conversationId)
    || (isSubmitting.value && session.conversationId === sessionId.value);
}
function guardTitle(session: SessionOverview): string | undefined {
  if (!canMutateSession(session)) {
    if (runtimeStore.isSubmitting && session.conversationId === sessionId.value) {
      return SIDEBAR_COPY.disabledSubmittingTooltip;
    }
    if (isRunning(session)) return SIDEBAR_COPY.disabledRunningTooltip;
    return "当前操作进行中，请稍候";
  }
  return undefined;
}
function rowNoticeFor(prefix: string): string | undefined {
  return rowNotice.value?.key.startsWith(prefix) ? rowNotice.value.message : undefined;
}
function canMutateSession(session: SessionOverview): boolean {
  if (isTransientSession(session)) return false;
  if (isRunning(session)) return false;
  if (sessionOperation.value) return false;
  return !runtimeStore.isSessionDeleting(session.conversationId);
}
function canDeleteViaMenu(session: SessionOverview): boolean {
  return canMutateSession(session);
}

// 菜单项数组必须保持引用稳定（reka 内部 watcher 对不稳定 props 会循环更新并
// 卸载内容）：按会话/工作区 id 缓存，仅在相关响应式输入变化时重建。
const sessionMenuItemsCache = computed(() => {
  const map = new Map<string, DropdownMenuItemSpec[]>();
  const build = (session: SessionOverview) => {
    const guard = guardTitle(session);
    const mutable = canMutateSession(session);
    if (!isTauriRuntime.value) {
      map.set(session.conversationId, [
        { id: "delete", label: SIDEBAR_COPY.menuDeleteConversation, icon: Trash2, danger: true }
      ]);
      return;
    }
    map.set(session.conversationId, [
      { id: "rename", label: SIDEBAR_COPY.menuRenameConversation, icon: Pencil, disabled: !mutable, disabledTitle: guard },
      session.archived
        ? { id: "unarchive", label: SIDEBAR_COPY.menuUnarchiveConversation, icon: ArchiveRestore, disabled: !mutable, disabledTitle: guard }
        : { id: "archive", label: SIDEBAR_COPY.menuArchiveConversation, icon: Archive, disabled: !mutable, disabledTitle: guard },
      { id: "delete", label: SIDEBAR_COPY.menuDeleteConversation, icon: Trash2, danger: true, disabled: !canDeleteViaMenu(session), disabledTitle: guard }
    ]);
  };
  for (const session of tree.value.flatZone) build(session);
  for (const group of tree.value.workspaces) for (const s of group.sessions) build(s);
  return map;
});

function sessionMenuItems(session: SessionOverview): DropdownMenuItemSpec[] {
  return (
    sessionMenuItemsCache.value.get(session.conversationId) ?? [
      { id: "delete", label: SIDEBAR_COPY.menuDeleteConversation, danger: true }
    ]
  );
}

const workspaceMenuItemsCache = computed(() => {
  const map = new Map<string, DropdownMenuItemSpec[]>();
  for (const workspace of workspaceList.value) {
    if (workspace.id === DEFAULT_WORKSPACE_ID) continue;
    map.set(workspace.id, [
      { id: "rename", label: SIDEBAR_COPY.menuRenameWorkspace, icon: Pencil },
      { id: "delete", label: SIDEBAR_COPY.menuDeleteWorkspace, icon: Trash2, danger: true }
    ]);
  }
  return map;
});

function workspaceMenuItems(workspaceId: string): DropdownMenuItemSpec[] {
  return workspaceMenuItemsCache.value.get(workspaceId) ?? [];
}

function onSessionMenuSelect(session: SessionOverview, itemId: string) {
  const headline = sessionHeadline(session);
  if (itemId === "rename") startRename(`s:${session.conversationId}`, headline);
  if (itemId === "archive") {
    openConfirm({
      key: `s:${session.conversationId}:archive`,
      kind: "session-archive",
      title: headline,
      sessionId: session.conversationId
    });
  }
  if (itemId === "unarchive") {
    void runtimeStore.unarchiveSession(session.conversationId);
  }
  if (itemId === "delete") {
    openConfirm({
      key: `s:${session.conversationId}:delete`,
      kind: "session-delete",
      title: headline,
      sessionId: session.conversationId
    });
  }
}

function onWorkspaceMenuSelect(workspaceId: string, name: string, itemId: string) {
  if (itemId === "rename") startRename(`ws:${workspaceId}`, name);
  if (itemId === "delete") {
    const count = tree.value.workspaces.find((g) => g.key === workspaceId)?.count ?? 0;
    openConfirm({
      key: `ws:${workspaceId}`,
      kind: "workspace-delete",
      title: name,
      count,
      workspaceId
    });
  }
}

// ── 确认处理器（受控确认标准模板：inflight→await→成功关/失败停留） ────────
async function runConfirm(kind: ConfirmKind, target: ConfirmTarget) {
  // 契约①③：捕获结算归属——飞行中被取消时，失败降级为行内一次性提示，
  // 成功不误关他人弹层；弹层仍开着且属于本目标 → 错误槽停留可重试。
  const targetKey = target.key;
  confirmState.loading = true;
  confirmState.error = "";
  let outcome: { ok: boolean; error?: string };
  try {
    if (kind === "workspace-delete") {
      outcome = await runtimeStore.deleteWorkspace(target.workspaceId ?? "");
    } else if (kind === "session-archive") {
      outcome = await runtimeStore.archiveSession(target.sessionId ?? "");
    } else {
      try {
        await runtimeStore.deleteSession(target.sessionId ?? "");
        outcome = { ok: true };
      } catch (error) {
        outcome = { ok: false, error: String(error) };
      }
    }
  } finally {
    confirmState.loading = false;
  }
  if (kind === "workspace-delete" && outcome.ok && target.workspaceId && collapsedWorkspaces.value.has(target.workspaceId)) {
    const next = new Set(collapsedWorkspaces.value);
    next.delete(target.workspaceId);
    collapsedWorkspaces.value = next;
    saveCollapsedWorkspaces(next);
  }
  const mine = confirmTarget.value?.key === targetKey;
  if (!outcome.ok && mine) {
    confirmState.error = `${SIDEBAR_COPY.confirmFailurePrefix}${outcome.error ?? "未知错误"}`;
    return;
  }
  if (!outcome.ok) {
    rowNotice.value = {
      key: targetKey,
      message: `${SIDEBAR_COPY.confirmFailurePrefix}${outcome.error ?? "未知错误"}`
    };
    if (rowNoticeTimer !== undefined) window.clearTimeout(rowNoticeTimer);
    rowNoticeTimer = window.setTimeout(() => {
      rowNotice.value = null;
    }, 6000);
    return;
  }
  if (mine) closeConfirm();
}

// ── 工作区折叠状态管理（本地持久化，独立于全局侧栏折叠） ────────────────────
const collapsedWorkspaces = ref<Set<string>>(loadCollapsedWorkspaces());

function loadCollapsedWorkspaces(): Set<string> {
  if (typeof window === "undefined") return new Set();
  try {
    const raw = window.localStorage.getItem(WORKSPACE_COLLAPSED_STORAGE_KEY);
    if (!raw) return new Set();
    const parsed = JSON.parse(raw);
    if (Array.isArray(parsed)) {
      return new Set(parsed.filter((id): id is string => typeof id === "string"));
    }
  } catch {
    // 忽略异常 JSON
  }
  return new Set();
}

function saveCollapsedWorkspaces(set: Set<string>) {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(WORKSPACE_COLLAPSED_STORAGE_KEY, JSON.stringify([...set]));
  } catch {
    // 忽略存储异常
  }
}

function isGroupCollapsed(workspaceId: string): boolean {
  return collapsedWorkspaces.value.has(workspaceId);
}

function toggleGroupCollapse(workspaceId: string) {
  if (renamingKey.value === `ws:${workspaceId}`) return;
  const next = new Set(collapsedWorkspaces.value);
  if (next.has(workspaceId)) {
    next.delete(workspaceId);
  } else {
    next.add(workspaceId);
  }
  collapsedWorkspaces.value = next;
  saveCollapsedWorkspaces(next);
}

// ── 其余 UI 状态 ──────────────────────────────────────────────────────────
const menuInteractiveClass =
  "transition-colors cursor-pointer hover:bg-[#f6dfb8] hover:text-stone-900";
const menuSelectedClass = "bg-[#f6dfb8] text-stone-900";

const hasPersistableMessages = (list: ChatMessage[]) =>
  list.some(
    (message) =>
      (message.role === "user" || message.role === "assistant") && message.content.trim().length > 0
  );

const canCreateSession = computed(
  () => !sessionOperation.value
);
function canCreateSessionInWorkspace(_workspaceId: string): boolean {
  return !sessionOperation.value;
}
function workspaceRowNewTitle(workspaceId: string): string {
  if (sessionWorkspaceId.value === workspaceId && !hasPersistableMessages(messages.value)) {
    return SIDEBAR_COPY.workspaceRowAlreadyBlankHint;
  }
  return SIDEBAR_COPY.newConversationHere;
}
const createSessionTitle = computed(() => {
  if (isSubmitting.value) {
    return SIDEBAR_COPY.newSessionRunningHint;
  }
  return hasPersistableCurrentSession.value
    ? SIDEBAR_COPY.newSessionDefaultHint
    : SIDEBAR_COPY.newSessionAlreadyBlankHint;
});

function loadStoredBoolean(key: string, fallback: boolean) {
  if (typeof window === "undefined") return fallback;
  return window.localStorage.getItem(key) === "1";
}

const sidebarCollapsed = computed(() => collapsed.value || props.forceCollapsed);
const asideClass = computed(() =>
  sidebarCollapsed.value ? "w-[3.4rem] shrink-0" : "w-[17.5rem] shrink-0 xl:w-[18.5rem]"
);

function toggleCollapsed() {
  if (props.forceCollapsed) return;
  collapsed.value = !collapsed.value;
  if (typeof window !== "undefined") {
    window.localStorage.setItem(SESSION_SIDEBAR_STORAGE_KEY, collapsed.value ? "1" : "0");
  }
}

function navigate(page: SidebarNavigationPage) {
  emit("navigate", page);
}

function workspaceDeleteDescription(name: string, count: number): string {
  return SIDEBAR_COPY.deleteWorkspaceDescription(name, count);
}

function confirmPopoverProps(
  kind: ConfirmKind,
  target: ConfirmTarget | null
): { title: string; description: string; confirmText: string } {
  if (!target) {
    return { title: "", description: "", confirmText: "" };
  }
  if (kind === "workspace-delete") {
    return {
      title: SIDEBAR_COPY.deleteWorkspaceTitle,
      description: workspaceDeleteDescription(target.title, target.count ?? 0),
      confirmText: SIDEBAR_COPY.deleteWorkspaceConfirm
    };
  }
  if (kind === "session-archive") {
    return {
      title: SIDEBAR_COPY.archiveTitle,
      description: SIDEBAR_COPY.archiveDescription,
      confirmText: SIDEBAR_COPY.archiveConfirm
    };
  }
  return { title: SIDEBAR_COPY.deleteConversationTitle, description: "", confirmText: SIDEBAR_COPY.deleteConversationConfirm };
}
</script>

<template>
  <aside
    class="h-full min-h-0 min-w-0 overflow-hidden border-r border-stone-200/75 bg-[#fbf7f0]/88 transition-[width] duration-200 ease-in-out"
    :class="asideClass"
  >
    <div
      class="flex h-full min-h-0 flex-col transition-[padding] duration-200 ease-in-out"
      :class="sidebarCollapsed ? 'items-center px-1 pb-3 pt-0' : 'px-3 pb-3 pt-0 sm:px-3.5'"
    >
      <div
        class="flex h-11 w-full shrink-0 items-center gap-2"
        :class="sidebarCollapsed ? 'justify-center' : 'justify-between'"
        data-tauri-drag-region
      >
        <button
          v-if="!sidebarCollapsed"
          class="flex min-w-0 items-center gap-2 text-left"
          type="button"
          data-testid="session-sidebar-brand"
          @mousedown.stop
          @click="navigate('home')"
        >
          <PonyBrandIcon class-name="h-6 w-6 shrink-0 rounded-[0.55rem]" />
          <div class="truncate text-[0.92rem] font-semibold tracking-[-0.03em] text-stone-950">Pony Agent</div>
        </button>

        <button
          class="inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md bg-transparent text-stone-500 transition hover:cursor-pointer hover:bg-[#f7e3bf] hover:text-stone-900 disabled:cursor-not-allowed disabled:opacity-45 disabled:hover:bg-transparent disabled:hover:text-stone-500"
          type="button"
          data-testid="session-sidebar-collapse"
          :disabled="forceCollapsed"
          :title="forceCollapsed ? '窗口过窄，侧边栏已自动收起' : sidebarCollapsed ? '展开侧边栏' : '收起侧边栏'"
          :aria-label="forceCollapsed ? '窗口过窄，侧边栏已自动收起' : sidebarCollapsed ? '展开侧边栏' : '收起侧边栏'"
          @mousedown.stop
          @click="toggleCollapsed"
        >
          <PanelLeftClose v-if="!sidebarCollapsed" class="h-3.5 w-3.5" />
          <PanelLeft v-else class="h-3.5 w-3.5" />
        </button>
      </div>

      <!-- 折叠 rail -->
      <div
        v-if="sidebarCollapsed"
        class="mt-4 flex flex-1 flex-col items-center gap-2"
        data-testid="session-sidebar-collapsed"
      >
        <button
          class="inline-flex h-9 w-9 items-center justify-center rounded-[0.75rem] bg-[#fbf4e8] shadow-[0_1px_0_rgba(28,25,23,0.03)]"
          type="button"
          title="Pony Agent"
          data-testid="session-sidebar-brand-collapsed"
          @click="navigate('home')"
        >
          <PonyBrandIcon class-name="h-7 w-7 shrink-0 rounded-[0.65rem]" />
        </button>
        <button
          class="inline-flex h-8 w-8 items-center justify-center rounded-[0.42rem] bg-transparent text-stone-500 transition hover:bg-[#f7e3bf] hover:text-stone-900 disabled:cursor-not-allowed disabled:text-stone-300"
          type="button"
          :disabled="!canCreateSession"
          :title="createSessionTitle"
          data-testid="session-sidebar-new-chat-collapsed"
          @click="createNewSession"
        >
          <Plus class="h-4 w-4" />
        </button>
        <button
          class="relative inline-flex h-8 w-8 items-center justify-center rounded-[0.42rem] transition"
          :class="props.currentPage === 'home' ? 'bg-[#f7e3bf] text-stone-900' : 'bg-transparent text-stone-500 hover:bg-[#f7e3bf] hover:text-stone-900'"
          type="button"
          title="对话工作区"
          data-testid="session-sidebar-home-collapsed"
          @click="navigate('home')"
        >
          <FolderOpen class="h-4 w-4" />
          <span
            v-if="Object.keys(runtimeStore.runningSessionMap).length > 0"
            class="absolute -right-0.5 -top-0.5 h-2 w-2 animate-pulse rounded-full bg-amber-500"
            data-testid="session-sidebar-collapsed-running-indicator"
          />
        </button>
        <button
          class="relative mt-auto inline-flex h-8 w-8 items-center justify-center rounded-[0.42rem] transition"
          :class="props.currentPage === 'settings' ? 'bg-[#f7e3bf] text-stone-900' : 'bg-transparent text-stone-500 hover:bg-[#f7e3bf] hover:text-stone-900'"
          type="button"
          title="设置"
          data-testid="session-sidebar-nav-settings-collapsed"
          @click="navigate('settings')"
        >
          <Settings class="h-4 w-4" />
          <span
            v-if="updateStore.hasUpdate"
            class="absolute right-1 top-1 h-2 w-2 rounded-full bg-amber-500"
            title="发现新版本"
            data-testid="session-sidebar-nav-settings-collapsed-update-badge"
          />
        </button>
      </div>

      <template v-else>
        <!-- 展开态：顶层新对话（恒落默认工作区平铺区） -->
        <div class="mt-4 flex items-center gap-1.5" data-testid="session-sidebar-actions">
          <button
            class="flex h-8 min-w-0 flex-1 items-center gap-2 rounded-[0.2rem] px-1.5 text-[12px] font-medium text-stone-700 disabled:cursor-not-allowed disabled:text-stone-300"
            :class="menuInteractiveClass"
            type="button"
            :disabled="!canCreateSession"
            :title="createSessionTitle"
            data-testid="session-sidebar-new-chat"
            @click="createNewSession"
          >
            <Plus class="h-3.5 w-3.5" />
            <span>新对话</span>
          </button>
        </div>

        <ScrollArea class="mt-3 min-h-0 flex-1" viewport-class="pr-1.5">
          <section data-testid="session-sidebar-tree">
            <!-- 一级标题行（不可折叠）+ 选项菜单 + 右端添加工作区 -->
            <div class="flex w-full items-center justify-between gap-2 px-1.5 py-2">
              <div class="flex min-w-0 items-center gap-2 text-[11px] font-medium tracking-[0.12em] text-stone-500 uppercase">
                <span class="shrink-0">{{ SIDEBAR_COPY.sectionTitle }}</span>
              </div>
              <div class="flex items-center gap-1">
                <DropdownMenu
                  :items="[
                    {
                      id: 'toggle-archived',
                      label: showArchivedSessions ? SIDEBAR_COPY.filterHideArchived : SIDEBAR_COPY.filterAllSessions,
                      icon: showArchivedSessions ? Archive : ArchiveRestore
                    }
                  ]"
                  align="end"
                  @select="(itemId) => {
                    if (itemId === 'toggle-archived') {
                      showArchivedSessions = !showArchivedSessions;
                    }
                  }"
                >
                  <button
                    class="inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-[0.35rem] text-stone-600 transition hover:bg-[#f7e3bf] hover:text-stone-950"
                    type="button"
                    :title="showArchivedSessions ? SIDEBAR_COPY.filterHideArchived : SIDEBAR_COPY.filterAllSessions"
                    aria-label="视图选项"
                    data-testid="sidebar-view-options-button"
                  >
                    <Ellipsis class="h-4 w-4" />
                  </button>
                </DropdownMenu>
                <TooltipProvider v-if="isTauriRuntime" :delay-duration="300">
                  <Tooltip :text="SIDEBAR_COPY.addWorkspaceTooltip" side="bottom">
                    <button
                      class="inline-flex h-6 w-6 shrink-0 items-center justify-center rounded-[0.35rem] text-stone-600 transition hover:bg-[#f7e3bf] hover:text-stone-950"
                      type="button"
                      aria-label="添加工作区"
                      data-testid="workspace-add-button"
                      @click="openAddWorkspaceFlow"
                    >
                      <FolderPlus class="h-4 w-4" />
                    </button>
                  </Tooltip>
                </TooltipProvider>
              </div>
            </div>

            <p
              v-if="workspaceError"
              class="mx-1.5 mb-1 rounded-[0.25rem] bg-rose-50/80 px-1.5 py-1 text-[10px] leading-4 text-rose-600"
              data-testid="workspace-error"
            >
              {{ workspaceError }}
            </p>


            <!-- 平铺区 -->
            <div class="space-y-0.5 -mr-1.5 pt-1">
              <div
                v-for="session in partitionPreview(tree.flatZone)"
                :key="`flat-${session.conversationId}`"
                class="group relative rounded-l-[0.2rem] rounded-r-none mr-0"
                :class="session.conversationId === sessionId ? menuSelectedClass : menuInteractiveClass"
                data-testid="flat-zone-session-row"
              >
                <SessionRow
                  :session="session"
                  :menu-items="sessionMenuItems(session)"
                  :selected="session.conversationId === sessionId"
                  :renaming="renamingKey === `s:${session.conversationId}`"
                  :rename-draft="renameDraft"
                  :rename-error="renameError"
                  :renaming-busy="renamingBusy"
                  :hide-menu="isTransientSession(session)"
                  @open-session="(id: string) => { if (currentPage !== 'home') navigate('home'); runtimeStore.switchSession(id); }"
                  @menu-select="(id: string) => onSessionMenuSelect(session, id)"
                  @update:rename-draft="(v: string) => (renameDraft = v)"
                  @submit-rename="submitRename"
                  @cancel-rename="cancelRename"
                />
                <template v-if="confirmTarget?.kind === 'session-archive' && confirmTarget.sessionId === session.conversationId">
                  <ConfirmPopover
                    v-bind="confirmPopoverProps('session-archive', confirmTarget)"
                    :open="true"
                    :loading="confirmState.loading"
                    :error="confirmState.error"
                    @confirm="runConfirm('session-archive', confirmTarget)"
                    @update:open="(v: boolean) => { if (!v) closeConfirm(); }"
                  >
                    <span class="pointer-events-none absolute right-2 top-1/2 h-4 w-4 -translate-y-1/2" aria-hidden="true" />
                  </ConfirmPopover>
                </template>
                <template v-else-if="confirmTarget?.kind === 'session-delete' && confirmTarget.sessionId === session.conversationId">
                  <ConfirmPopover
                    v-bind="confirmPopoverProps('session-delete', confirmTarget)"
                    :open="true"
                    :loading="confirmState.loading"
                    :error="confirmState.error"
                    @confirm="runConfirm('session-delete', confirmTarget)"
                    @update:open="(v: boolean) => { if (!v) closeConfirm(); }"
                  >
                    <span class="pointer-events-none absolute right-2 top-1/2 h-4 w-4 -translate-y-1/2" aria-hidden="true" />
                  </ConfirmPopover>
                </template>
                <p
                  v-if="rowNoticeFor(`s:${session.conversationId}:`)"
                  class="px-1.5 pb-0.5 text-[10px] leading-3.5 text-rose-600"
                  data-testid="row-notice"
                >
                  {{ rowNoticeFor(`s:${session.conversationId}:`) }}
                </p>
              </div>
            </div>

            <!-- 各工作区组 -->
            <div
              v-for="group in tree.workspaces"
              :key="group.key"
              class="pt-1"
              :data-testid="`workspace-group-${group.key}`"
            >
              <div
                class="group/ws relative flex w-full items-center justify-between gap-1.5 rounded-[0.2rem] px-1.5 py-1 hover:bg-[#f6dfb8]/60 cursor-pointer select-none"
                :data-testid="`workspace-row-header-${group.key}`"
                @click="toggleGroupCollapse(group.key)"
              >
                <span class="flex min-w-0 flex-1 items-center gap-1.5 text-[12px] font-medium text-stone-700">
                  <button
                    type="button"
                    class="inline-flex h-3.5 w-3.5 shrink-0 items-center justify-center rounded-[0.2rem] text-stone-400 transition-colors hover:text-stone-900"
                    :data-testid="`workspace-row-toggle-${group.key}`"
                    :aria-label="isGroupCollapsed(group.key) ? '展开工作区' : '折叠工作区'"
                    @click.stop="toggleGroupCollapse(group.key)"
                  >
                    <ChevronRight
                      class="h-3 w-3 shrink-0 transition-transform duration-150"
                      :class="{ 'rotate-90': !isGroupCollapsed(group.key) }"
                    />
                  </button>
                  <Folder class="h-3.5 w-3.5 shrink-0 text-stone-700" />
                  <input
                    v-if="renamingKey === `ws:${group.key}`"
                    v-model="renameDraft"
                    class="min-w-0 flex-1 rounded-[0.2rem] border border-amber-300 bg-white px-1 py-0.5 text-[12px] outline-none"
                    maxlength="64"
                    :disabled="renamingBusy"
                    data-testid="workspace-rename-input"
                    @click.stop
                    @keydown.enter.prevent="submitRenameOnEnter($event)"
                    @keydown.esc.prevent="cancelRename"
                  />
                  <span v-else class="truncate">{{ group.name }}</span>
                  <span class="shrink-0 text-[10px] font-normal text-stone-400">{{ group.count }}</span>
                </span>
                <span
                  v-if="renamingKey !== `ws:${group.key}`"
                  class="flex shrink-0 items-center gap-0.5 opacity-0 transition group-hover/ws:opacity-100 group-focus-within/ws:opacity-100"
                  @click.stop
                >
                  <button
                    v-if="isTauriRuntime"
                    class="inline-flex h-4 w-4 items-center justify-center rounded-[0.2rem] text-stone-400 transition hover:bg-[#f7e3bf] hover:text-stone-900 disabled:cursor-not-allowed disabled:opacity-40"
                    type="button"
                    :disabled="!canCreateSessionInWorkspace(group.key)"
                    :title="workspaceRowNewTitle(group.key)"
                    :data-testid="`workspace-row-new-${group.key}`"
                    @click="createSessionInWorkspace(group.key)"
                  >
                    <Plus class="h-3 w-3" />
                  </button>
                  <DropdownMenu
                    v-if="isTauriRuntime"
                    :items="workspaceMenuItems(group.key)"
                    @select="(id: string) => onWorkspaceMenuSelect(group.key, group.name, id)"
                  >
                    <button
                      class="inline-flex h-4 w-4 items-center justify-center rounded-[0.2rem] text-stone-400 transition hover:bg-[#f7e3bf] hover:text-stone-900"
                      type="button"
                      :aria-label="formatSidebarCopy(SIDEBAR_COPY.workspaceActionsAria, { name: group.name })"
                      :data-testid="`workspace-row-menu-${group.key}`"
                    >
                      <Ellipsis class="h-3 w-3" />
                    </button>
                  </DropdownMenu>
                </span>

                <span v-if="renamingKey === `ws:${group.key}`" class="flex shrink-0 items-center gap-1" @click.stop>
                  <button class="text-[10px] text-stone-500 transition hover:text-stone-900 disabled:opacity-50" type="button" :disabled="renamingBusy" data-testid="workspace-rename-submit" @click="submitRename">确认</button>
                  <button class="text-[10px] text-stone-400 transition hover:text-stone-700" type="button" @click="cancelRename">取消</button>
                </span>
                <p
                  v-if="renamingKey === `ws:${group.key}` && renameError"
                  class="absolute -bottom-3.5 left-6 z-10 text-[10px] leading-3 text-rose-600"
                  data-testid="workspace-rename-error"
                >
                  {{ renameError }}
                </p>

                <p
                  v-if="rowNotice?.key === `ws:${group.key}`"
                  class="px-1.5 pb-0.5 text-[10px] leading-3.5 text-rose-600"
                  data-testid="workspace-row-notice"
                >
                  {{ rowNotice.message }}
                </p>
                <ConfirmPopover
                  v-if="confirmTarget?.key === `ws:${group.key}`"
                  :title="SIDEBAR_COPY.deleteWorkspaceTitle"
                  :description="workspaceDeleteDescription(confirmTarget.title, confirmTarget.count ?? 0)"
                  :confirm-text="SIDEBAR_COPY.deleteWorkspaceConfirm"
                  :open="true"
                  :loading="confirmState.loading"
                  :error="confirmState.error"
                  align="end"
                  @confirm="runConfirm('workspace-delete', confirmTarget)"
                  @update:open="(v: boolean) => { if (!v) closeConfirm(); }"
                >
                  <span class="pointer-events-none absolute right-2 top-1/2 h-4 w-4 -translate-y-1/2" aria-hidden="true" />
                </ConfirmPopover>
              </div>

              <div
                v-if="!isGroupCollapsed(group.key)"
                class="space-y-0.5 -mr-1.5 pl-6"
                :data-testid="`workspace-sessions-${group.key}`"
              >
                <div
                  v-for="session in partitionPreview(group.sessions)"
                  :key="session.conversationId"
                  class="group relative rounded-l-[0.2rem] rounded-r-none mr-0"
                  :class="session.conversationId === sessionId ? menuSelectedClass : menuInteractiveClass"
                  :data-testid="`workspace-session-row-${group.key}-${session.conversationId}`"
                >
                  <SessionRow
                    :session="session"
                    :menu-items="sessionMenuItems(session)"
                    :selected="session.conversationId === sessionId"
                    :renaming="renamingKey === `s:${session.conversationId}`"
                    :rename-draft="renameDraft"
                    :rename-error="renameError"
                    :renaming-busy="renamingBusy"
                    :hide-menu="isTransientSession(session)"
                    @open-session="(id: string) => { if (currentPage !== 'home') navigate('home'); runtimeStore.switchSession(id); }"
                    @menu-select="(id: string) => onSessionMenuSelect(session, id)"
                    @update:rename-draft="(v: string) => (renameDraft = v)"
                    @submit-rename="submitRename"
                    @cancel-rename="cancelRename"
                  />
                  <template v-if="confirmTarget?.kind === 'session-archive' && confirmTarget.sessionId === session.conversationId">
                    <ConfirmPopover
                      v-bind="confirmPopoverProps('session-archive', confirmTarget)"
                      :open="true"
                      :loading="confirmState.loading"
                      :error="confirmState.error"
                      @confirm="runConfirm('session-archive', confirmTarget)"
                      @update:open="(v: boolean) => { if (!v) closeConfirm(); }"
                    >
                      <span class="pointer-events-none absolute right-2 top-1/2 h-4 w-4 -translate-y-1/2" aria-hidden="true" />
                    </ConfirmPopover>
                  </template>
                  <template v-else-if="confirmTarget?.kind === 'session-delete' && confirmTarget.sessionId === session.conversationId">
                    <ConfirmPopover
                      v-bind="confirmPopoverProps('session-delete', confirmTarget)"
                      :open="true"
                      :loading="confirmState.loading"
                      :error="confirmState.error"
                      @confirm="runConfirm('session-delete', confirmTarget)"
                      @update:open="(v: boolean) => { if (!v) closeConfirm(); }"
                    >
                      <span class="pointer-events-none absolute right-2 top-1/2 h-4 w-4 -translate-y-1/2" aria-hidden="true" />
                    </ConfirmPopover>
                  </template>
                  <p
                    v-if="rowNoticeFor(`s:${session.conversationId}:`)"
                    class="px-1.5 pb-0.5 text-[10px] leading-3.5 text-rose-600"
                    data-testid="row-notice"
                  >
                    {{ rowNoticeFor(`s:${session.conversationId}:`) }}
                  </p>
                </div>
              </div>
            </div>

            <button
              v-if="hasHiddenSessions && !showAllPartitions"
              class="w-full px-1.5 py-1 text-left text-[11px] font-normal leading-5 text-stone-500 transition hover:text-stone-900"
              type="button"
              data-testid="session-sidebar-show-more-conversations"
              @click="showAllPartitions = true"
            >
              显示全部
            </button>
          </section>
        </ScrollArea>

        <div class="mt-auto space-y-0.5 pt-2">
          <button
            class="relative flex w-full items-center justify-start gap-2 rounded-[0.2rem] px-1.5 py-2 text-left"
            :class="props.currentPage === 'settings' ? menuSelectedClass : `${menuInteractiveClass} text-stone-800`"
            type="button"
            data-testid="session-sidebar-nav-settings"
            @click="navigate('settings')"
          >
            <Settings class="h-3.5 w-3.5" />
            <span class="text-[12px] font-bold leading-4">设置</span>
            <span
              v-if="updateStore.hasUpdate"
              class="absolute right-1.5 top-1.5 h-2 w-2 rounded-full bg-amber-500"
              title="发现新版本"
              data-testid="session-sidebar-nav-settings-update-badge"
            />
          </button>
        </div>
      </template>
    </div>
  </aside>
</template>

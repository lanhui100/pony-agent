<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { TooltipProvider } from "reka-ui";
import { Check, Copy, Folder, PanelRight } from "lucide-vue-next";
import HomeSidebar from "@/components/HomeSidebar.vue";
import HomeSessionSidebar from "@/components/HomeSessionSidebar.vue";
import HomeWorkspace from "@/components/HomeWorkspace.vue";
import WindowControls from "@/components/WindowControls.vue";
import ConfigPage from "@/components/config/ConfigPage.vue";
import AppStartupScreen from "@/components/AppStartupScreen.vue";
import WebAuthPrompt from "@/components/WebAuthPrompt.vue";
import WebDirectoryPickerModal from "@/components/WebDirectoryPickerModal.vue";
import { isNativeDesktop } from "@/lib/tauri";
import {
  bootstrapWebAuth,
  getWebAuthState,
  isWebBackendAvailable,
  subscribeWebAuthState,
  type WebAuthState,
} from "@/lib/webTransport";
import ErrorBoundary from "@/components/common/ErrorBoundary.vue";
import { addBreadcrumb } from "@/lib/telemetry";
import { useGoalStore } from "@/stores/goal";
import { useJobsStore } from "@/stores/jobs";
import { usePlanStore } from "@/stores/plan";
import { useProviderStore } from "@/stores/providers";
import { useRuntimeStore } from "@/stores/runtime";
import { useSettingsStore } from "@/stores/settings";
import { useTeamStore } from "@/stores/team";
import { useUpdateStore } from "@/stores/update";
import { useWorkspacePanelsStore } from "@/stores/workspace-panels";
import { useCopyFeedback } from "@/composables/useTraceProjection";
import { DEFAULT_WORKSPACE_ID } from "@/lib/runtime/workspace-constants";
import type { ConfigTab, SidebarNavigationPage } from "@/types/config";

type AppPage = "home" | "config";

const RIGHT_SIDEBAR_OPEN_STORAGE_KEY = "pony-agent.ui.right-sidebar-open";
const AUTO_CLOSE_RIGHT_SIDEBAR_WIDTH = 1000;
const AUTO_COLLAPSE_LEFT_SIDEBAR_WIDTH = 820;
const currentPage = ref<AppPage>("home");

watch(currentPage, (newPage, oldPage) => {
  addBreadcrumb("navigation", "navigate_page", {
    from: oldPage,
    to: newPage,
  });
});
const isInitializing = ref(true);
const startupStageText = ref("正在加载工作区与模型引擎...");
// PA-096：配置页 tab 为会话内受控状态。两个一级键（模型配置/设置）本身是
// 显式目的地，应用启动后总从 home 开始——持久化该值只会产生只写不读的死状态。
const configTab = ref<ConfigTab>("general");
const rightSidebarPreferredOpen = ref(false);
const windowWidth = ref(typeof window !== "undefined" ? window.innerWidth : Number.POSITIVE_INFINITY);
const goalStore = useGoalStore();
const jobsStore = useJobsStore();
const planStore = usePlanStore();
const providerStore = useProviderStore();
const runtimeStore = useRuntimeStore();
const settingsStore = useSettingsStore();
const teamStore = useTeamStore();
const workspacePanelsStore = useWorkspacePanelsStore();
// PA-099：更新检测 store（initialize 只水合缓存，网络检查在内部 void 后台化）。
const updateStore = useUpdateStore();
const { copiedKey, copyText, resetCopy, dispose: disposeCopyFeedback } = useCopyFeedback();
const isResizing = ref(false);
let resizeTimer: ReturnType<typeof setTimeout> | null = null;
let onBeforeUnload: (() => void) | null = null;
let onPageHide: (() => void) | null = null;
let onVisibility: (() => void) | null = null;
let longTaskObserver: PerformanceObserver | null = null;

const forceCloseRightSidebar = computed(() => windowWidth.value < AUTO_CLOSE_RIGHT_SIDEBAR_WIDTH);
const forceCollapseLeftSidebar = computed(() => windowWidth.value < AUTO_COLLAPSE_LEFT_SIDEBAR_WIDTH);
const hasActiveRightSidebarContent = computed(
  () =>
    Boolean(runtimeStore.governanceBlockDetail) ||
    goalStore.hasGoal ||
    workspacePanelsStore.activePanel === "goal" ||
    planStore.mode.active ||
    Boolean(planStore.mode.plan) ||
    planStore.todos.length > 0 ||
    teamStore.members.some((m) => m.target !== "lead") ||
    teamStore.members.length > 1 ||
    teamStore.subagentRuns.length > 0 ||
    teamStore.historyAgents.length > 0 ||
    teamStore.tasks.length > 0 ||
    jobsStore.jobs.length > 0
);
const canOpenRightSidebar = computed(
  () => hasActiveRightSidebarContent.value && !forceCloseRightSidebar.value
);
const rightSidebarOpen = computed(
  () => canOpenRightSidebar.value && rightSidebarPreferredOpen.value
);
const canCopyHeaderSessionId = computed(() => Boolean(runtimeStore.sessionId?.trim()));

// 左栏一级键高亮跟随派生导航态：config 页仅 general tab 对应"设置"键。
const sessionSidebarActivePage = computed<SidebarNavigationPage | null>(() => {
  if (currentPage.value === "config") {
    return configTab.value === "general" ? "settings" : null;
  }
  return currentPage.value === "home" ? "home" : null;
});

const activeHeaderWorkspaceName = computed(() => {
  const wsId = runtimeStore.sessionWorkspaceId;
  if (!wsId || wsId === DEFAULT_WORKSPACE_ID) return null;
  const matched = runtimeStore.workspaceList.find((w) => w.id === wsId);
  return matched?.name?.trim() || null;
});

const activeHeaderSessionTitle = computed(() => {
  const current = runtimeStore.sessionList.find((s) => s.conversationId === runtimeStore.sessionId);
  const rawTitle = current?.title?.trim() || current?.summary?.trim() || "";
  const isTransientEmpty =
    runtimeStore.messages.length === 0 &&
    (!current ||
      (current.title === "新对话" && current.turnCount === 0 && current.updatedAtMs === 0));
  if (isTransientEmpty) return null;
  return rawTitle || null;
});

const isActiveSessionRunning = computed(() => {
  const sid = runtimeStore.sessionId;
  return Boolean(runtimeStore.isSubmitting || (sid && runtimeStore.isSessionRunning(sid)));
});

const showDesktopWindowControlsDivider = computed(
  () => isNativeDesktop() && !isWebBackendAvailable()
);

// 左栏一级菜单请求映射：settings 打开配置页通用 tab；模型 tab 由配置页内 tabs 直达。
function handleSessionNavigate(page: SidebarNavigationPage) {
  if (page === "home") {
    currentPage.value = "home";
    return;
  }

  configTab.value = "general";
  currentPage.value = "config";
}

function logLifecycle(event: string) {
  console.info(`[pony-agent][app] ${event}`, {
    href: window.location.href,
    ts: new Date().toISOString(),
    messages: runtimeStore.messages.length,
    traces: runtimeStore.turnTraceHistory.length,
    phase: runtimeStore.phase
  });
}

function handleWindowResize() {
  windowWidth.value = window.innerWidth;
  if (!isResizing.value) {
    isResizing.value = true;
  }
  if (resizeTimer !== null) {
    clearTimeout(resizeTimer);
    resizeTimer = null;
  }
  resizeTimer = setTimeout(() => {
    isResizing.value = false;
  }, 200);
}

async function runStartupTask(label: string, task: () => Promise<unknown>) {
  try {
    await task();
  } catch (error) {
    console.error(`[pony-agent][app] startup failed: ${label}`, {
      error: String(error)
    });
  }
}

function setupLongTaskObserver() {
  if (typeof window === "undefined" || typeof PerformanceObserver === "undefined") {
    return;
  }

  try {
    longTaskObserver = new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) {
        if (entry.duration < 120) {
          continue;
        }
        console.warn("[pony-agent][perf] long-task", {
          name: entry.name,
          duration: entry.duration,
          startTime: entry.startTime,
          page: currentPage.value,
          sessionId: runtimeStore.sessionId,
          isSubmitting: runtimeStore.isSubmitting,
          messageCount: runtimeStore.messages.length
        });
      }
    });
    longTaskObserver.observe({ entryTypes: ["longtask"] });
  } catch {
    longTaskObserver = null;
  }
}

const webAuthState = ref<WebAuthState>(getWebAuthState());
const showWebAuthPrompt = computed(
  () => !isNativeDesktop() && webAuthState.value.status === "unauthenticated"
);
let unsubscribeWebAuth: (() => void) | null = null;

async function startWorkspaceBackend() {
  isInitializing.value = true;
  await Promise.all([
    runStartupTask("providerRegistry", () => providerStore.loadRegistry()),
    runStartupTask("appSettings", () => settingsStore.loadSettings()),
    runStartupTask("health", () => runtimeStore.fetchHealth()),
    runStartupTask("availableTools", () => runtimeStore.fetchAvailableTools()),
    runStartupTask("turnEvents", () => runtimeStore.initializeTurnEvents()),
    runStartupTask("workspaces", () => runtimeStore.loadWorkspaces()),
    // PA-099：更新角标水合（缓存恢复零网络；过期时后台补查不阻塞本链）。
    runStartupTask("updateCheck", () => updateStore.initialize())
  ]);
  startupStageText.value = "正在恢复会话状态...";
  await runStartupTask("sessions", () => runtimeStore.initializeSessions());
  isInitializing.value = false;
}

onMounted(async () => {
  logLifecycle("mounted");
  if (typeof window !== "undefined") {
    const storedSidebarPreference = window.localStorage.getItem(RIGHT_SIDEBAR_OPEN_STORAGE_KEY);
    if (storedSidebarPreference != null) {
      rightSidebarPreferredOpen.value = storedSidebarPreference !== "false";
    }
    windowWidth.value = window.innerWidth;
  }
  onBeforeUnload = () => {
    logLifecycle("beforeunload");
    runtimeStore.persistHistory();
  };
  onPageHide = () => logLifecycle("pagehide");
  onVisibility = () => logLifecycle(`visibility:${document.visibilityState}`);

  window.addEventListener("beforeunload", onBeforeUnload);
  window.addEventListener("pagehide", onPageHide);
  document.addEventListener("visibilitychange", onVisibility);
  window.addEventListener("resize", handleWindowResize, { passive: true });
  setupLongTaskObserver();

  unsubscribeWebAuth?.();
  unsubscribeWebAuth = subscribeWebAuthState((state) => {
    webAuthState.value = state;
  });

  if (!isNativeDesktop()) {
    const auth = await bootstrapWebAuth();
    webAuthState.value = auth;
    if (auth.status === "unauthenticated") {
      isInitializing.value = false;
      return;
    }
  }
  await startWorkspaceBackend();
});

onBeforeUnmount(() => {
  if (onBeforeUnload) {
    window.removeEventListener("beforeunload", onBeforeUnload);
  }
  if (onPageHide) {
    window.removeEventListener("pagehide", onPageHide);
  }
  if (onVisibility) {
    document.removeEventListener("visibilitychange", onVisibility);
  }
  window.removeEventListener("resize", handleWindowResize);
  if (resizeTimer !== null) {
    clearTimeout(resizeTimer);
    resizeTimer = null;
  }
  unsubscribeWebAuth?.();
  unsubscribeWebAuth = null;
  longTaskObserver?.disconnect();
  longTaskObserver = null;
  disposeCopyFeedback();
  logLifecycle("beforeUnmount");
});

watch(
  () => runtimeStore.sessionId,
  () => {
    resetCopy();
  }
);

watch(rightSidebarPreferredOpen, (value) => {
  if (typeof window !== "undefined") {
    window.localStorage.setItem(RIGHT_SIDEBAR_OPEN_STORAGE_KEY, value ? "true" : "false");
  }
});
</script>

<template>
  <TooltipProvider>
    <main
      class="relative flex flex-col h-screen overflow-hidden bg-transparent text-stone-900 select-none"
      :class="{ resizing: isResizing }"
    >
      <section
        class="flex min-h-0 flex-1 w-full min-w-0 bg-[radial-gradient(circle_at_top,rgba(248,226,184,0.10),transparent_26%),linear-gradient(180deg,#fdfbf9_0%,#faf7f2_48%,#f6f1ea_100%)]"
        data-testid="app-layout-shell"
      >
        <HomeSessionSidebar :current-page="sessionSidebarActivePage" :force-collapsed="forceCollapseLeftSidebar" @navigate="handleSessionNavigate" />

        <section class="relative flex flex-col min-h-0 min-w-0 flex-1">
          <!-- 极简沉浸毛玻璃顶栏：绝对定位悬浮于工作区顶缘，消息区可从下方穿过 -->
          <header
            class="absolute top-0 left-0 right-0 z-30 flex h-11 items-center justify-between gap-3 border-b border-stone-200/45 bg-[#fdfbf9]/68 px-4 backdrop-blur-md backdrop-saturate-150"
            data-tauri-drag-region
            data-testid="app-top-header"
          >
            <div class="pointer-events-none flex min-w-0 items-center gap-2">
              <template v-if="currentPage === 'home'">
                <span
                  v-if="activeHeaderWorkspaceName"
                  class="inline-flex max-w-[10rem] shrink-0 items-center gap-1 rounded-md bg-stone-900/[0.045] px-1.5 py-0.5 text-[11px] font-medium text-stone-500"
                  data-testid="app-header-workspace"
                >
                  <Folder class="h-3 w-3 shrink-0 text-amber-700/75" />
                  <span class="truncate">{{ activeHeaderWorkspaceName }}</span>
                </span>
                <span
                  v-if="activeHeaderWorkspaceName && activeHeaderSessionTitle"
                  class="text-xs text-stone-300"
                  aria-hidden="true"
                >/</span>
                <span
                  v-if="activeHeaderSessionTitle"
                  class="truncate text-[12.5px] font-medium text-stone-800"
                  data-testid="app-header-session-title"
                >
                  {{ activeHeaderSessionTitle }}
                </span>
                <span
                  v-else-if="!activeHeaderWorkspaceName"
                  class="text-[11.5px] text-stone-400"
                  data-testid="app-header-empty-hint"
                >
                  新对话
                </span>
                <span
                  v-if="isActiveSessionRunning"
                  class="inline-flex shrink-0 items-center gap-1 rounded-full bg-amber-500/12 px-2 py-0.5 text-[10px] font-medium text-amber-700"
                  data-testid="app-header-running-badge"
                >
                  <span class="h-1.5 w-1.5 animate-pulse rounded-full bg-amber-500" />
                  <span>运行中</span>
                </span>
              </template>
              <span
                v-else
                class="text-[12.5px] font-medium text-stone-600"
                data-testid="app-header-config-title"
              >
                设置
              </span>
            </div>

            <div class="flex shrink-0 items-center gap-1.5" @mousedown.stop>
              <button
                v-if="currentPage === 'home' && canOpenRightSidebar"
                type="button"
                class="relative inline-flex h-7 w-7 items-center justify-center rounded-md transition-[background-color,color] duration-200 ease-out hover:cursor-pointer"
                :class="
                  rightSidebarOpen
                    ? 'bg-[#f7e3bf]/70 text-stone-900 hover:bg-[#f7e3bf]'
                    : 'bg-transparent text-stone-500 hover:bg-stone-900/[0.05] hover:text-stone-900'
                "
                :aria-label="rightSidebarOpen ? '隐藏右侧边栏' : '显示右侧边栏'"
                :title="rightSidebarOpen ? '隐藏右侧边栏' : '显示右侧边栏'"
                :data-open="rightSidebarOpen ? 'true' : 'false'"
                data-testid="workspace-right-sidebar-toggle"
                @click="rightSidebarPreferredOpen = !rightSidebarPreferredOpen"
              >
                <PanelRight class="h-3.5 w-3.5" />
                <span
                  v-if="!rightSidebarOpen && hasActiveRightSidebarContent"
                  class="absolute right-1 top-1 h-1.5 w-1.5 rounded-full bg-amber-500 ring-2 ring-[#fdfbf9]"
                  data-testid="right-sidebar-active-dot"
                />
              </button>
              <button
                v-else-if="currentPage === 'home'"
                type="button"
                class="inline-flex h-7 w-7 items-center justify-center rounded-md bg-transparent text-stone-500 transition-[background-color,color] duration-200 ease-out hover:cursor-pointer hover:bg-stone-900/[0.05] hover:text-stone-900 disabled:cursor-not-allowed disabled:opacity-40"
                :disabled="!canCopyHeaderSessionId"
                :aria-label="copiedKey === 'session-id' ? '已复制会话 ID' : '复制会话 ID'"
                :title="copiedKey === 'session-id' ? '已复制会话 ID' : '复制会话 ID'"
                data-testid="app-header-copy-session-id"
                @click="copyText('session-id', runtimeStore.sessionId)"
              >
                <Check v-if="copiedKey === 'session-id'" class="h-3.5 w-3.5 text-emerald-600" />
                <Copy v-else class="h-3.5 w-3.5" />
              </button>
              <span
                v-if="currentPage === 'home' && showDesktopWindowControlsDivider"
                class="mx-1 h-3.5 w-px bg-stone-300/75"
                data-testid="app-header-window-divider"
                aria-hidden="true"
              />
              <WindowControls class="z-50" />
            </div>
          </header>

          <ErrorBoundary component-tag="AppMainSection" class="h-full flex-1 min-h-0 min-w-0">
            <Transition
              mode="out-in"
              enter-active-class="transition-all duration-300 ease-out"
              enter-from-class="translate-y-2 opacity-0"
              enter-to-class="translate-y-0 opacity-100"
              leave-active-class="transition-all duration-200 ease-in"
              leave-from-class="translate-y-0 opacity-100"
              leave-to-class="-translate-y-1 opacity-0"
            >
              <div
                v-if="currentPage === 'home'"
                key="page-home"
                class="relative flex min-h-0 min-w-0 flex-1 flex-col lg:flex-row"
                data-testid="home-layout-shell"
              >
                <div class="flex flex-col min-h-0 min-w-0 flex-1">
                  <ErrorBoundary component-tag="HomeWorkspaceSection">
                    <HomeWorkspace :right-sidebar-open="rightSidebarOpen" class="min-h-0 flex-1" />
                  </ErrorBoundary>
                </div>
                <div
                  :class="
                    rightSidebarOpen
                      ? 'max-h-[70rem] opacity-100 translate-x-0 lg:w-[20rem] lg:max-h-none xl:w-[21rem]'
                      : 'pointer-events-none max-h-0 opacity-0 translate-x-6 lg:w-0 lg:max-h-none'
                  "
                  class="min-h-0 min-w-0 shrink-0 overflow-hidden pt-11 transition-[width,max-height,opacity,transform] duration-300 ease-out"
                  :data-open="rightSidebarOpen ? 'true' : 'false'"
                  data-testid="home-right-sidebar-shell"
                >
                  <div class="h-full min-h-0 min-w-0 lg:w-[20rem] xl:w-[21rem]">
                    <ErrorBoundary component-tag="HomeSidebarSection">
                      <HomeSidebar />
                    </ErrorBoundary>
                  </div>
                </div>
              </div>

              <ConfigPage
                v-else
                key="page-config"
                v-model:tab="configTab"
                class="h-full pt-11"
              />
            </Transition>
          </ErrorBoundary>
        </section>
      </section>

      <!-- 启动全屏毛玻璃与初始化过渡屏 -->
      <AppStartupScreen
        :is-initializing="isInitializing"
        :stage-text="startupStageText"
      />
      <WebAuthPrompt
        v-if="showWebAuthPrompt"
        :error="webAuthState.lastError"
        @authenticated="startWorkspaceBackend"
      />
      <WebDirectoryPickerModal />
    </main>
  </TooltipProvider>
</template>

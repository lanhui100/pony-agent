<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { TooltipProvider } from "reka-ui";
import { Activity, ChevronLeft, ChevronRight } from "lucide-vue-next";
import HomeSidebar from "@/components/HomeSidebar.vue";
import HomeSessionSidebar from "@/components/HomeSessionSidebar.vue";
import HomeWorkspace from "@/components/HomeWorkspace.vue";
import WindowControls from "@/components/WindowControls.vue";
import TelemetryPage from "@/components/telemetry/TelemetryPage.vue";
import ConfigPage from "@/components/config/ConfigPage.vue";
import AppStartupScreen from "@/components/AppStartupScreen.vue";
import WebAuthPrompt from "@/components/WebAuthPrompt.vue";
import WebDirectoryPickerModal from "@/components/WebDirectoryPickerModal.vue";
import { isNativeDesktop } from "@/lib/tauri";
import {
  bootstrapWebAuth,
  getWebAuthState,
  subscribeWebAuthState,
  type WebAuthState,
} from "@/lib/webTransport";
import Tooltip from "@/components/ui/Tooltip.vue";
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
import type { ConfigTab, SidebarNavigationPage } from "@/types/config";

type AppPage = "home" | "config" | "telemetry";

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
// PA-099：更新检测 store（initialize 只水合缓存，网络检查在内部 void 后台化）。
const updateStore = useUpdateStore();
const isResizing = ref(false);
let resizeTimer: ReturnType<typeof setTimeout> | null = null;
let onBeforeUnload: (() => void) | null = null;
let onPageHide: (() => void) | null = null;
let onVisibility: (() => void) | null = null;
let longTaskObserver: PerformanceObserver | null = null;

const forceCloseRightSidebar = computed(() => windowWidth.value < AUTO_CLOSE_RIGHT_SIDEBAR_WIDTH);
const forceCollapseLeftSidebar = computed(() => windowWidth.value < AUTO_COLLAPSE_LEFT_SIDEBAR_WIDTH);
const rightSidebarOpen = computed(() => rightSidebarPreferredOpen.value && !forceCloseRightSidebar.value);
const hasActiveRightSidebarContent = computed(
  () =>
    goalStore.hasGoal ||
    planStore.mode.active ||
    Boolean(planStore.mode.plan) ||
    planStore.todos.length > 0 ||
    teamStore.members.some((m) => m.role !== "lead") ||
    teamStore.subagentRuns.length > 0 ||
    teamStore.tasks.length > 0 ||
    jobsStore.jobs.length > 0
);

// ADR 0013：左栏一级键高亮跟随派生导航态。观测页（telemetry）入口已移至右栏
// 浮动按钮，不经左栏——派生高亮为空；config 页仅 general tab 对应"设置"键。
const sessionSidebarActivePage = computed<SidebarNavigationPage | null>(() => {
  if (currentPage.value === "config") {
    return configTab.value === "general" ? "settings" : null;
  }
  return currentPage.value === "home" ? "home" : null;
});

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
  logLifecycle("beforeUnmount");
});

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
      <!-- 全平台无边框：顶部原生拖拽区域贯穿全宽，窗口控制按钮轻量浮动于右上角 -->
      <div
        class="absolute top-0 left-0 right-0 z-40 flex h-9 items-center justify-end pr-3"
        data-tauri-drag-region
      >
        <WindowControls class="z-50" />
      </div>

      <section
        class="flex min-h-0 flex-1 w-full min-w-0 gap-4 bg-[radial-gradient(circle_at_top,rgba(248,226,184,0.10),transparent_26%),linear-gradient(180deg,#fdfbf9_0%,#faf7f2_48%,#f6f1ea_100%)] pb-3 pt-9"
        data-testid="app-layout-shell"
      >
        <HomeSessionSidebar :current-page="sessionSidebarActivePage" :force-collapsed="forceCollapseLeftSidebar" @navigate="handleSessionNavigate" />

        <section class="flex flex-col min-h-0 min-w-0 flex-1">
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
                :class="rightSidebarOpen ? 'gap-4' : 'gap-0'"
                class="relative flex min-h-0 min-w-0 flex-1 flex-col transition-[gap] duration-300 ease-out lg:flex-row"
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
                  class="min-h-0 min-w-0 shrink-0 overflow-hidden transition-[width,max-height,opacity,transform] duration-300 ease-out"
                  :data-open="rightSidebarOpen ? 'true' : 'false'"
                  data-testid="home-right-sidebar-shell"
                >
                  <div class="h-full min-h-0 min-w-0 lg:w-[20rem] xl:w-[21rem]">
                    <ErrorBoundary component-tag="HomeSidebarSection">
                      <HomeSidebar />
                    </ErrorBoundary>
                  </div>
                </div>
                <!-- ADR 0013：观测入口——右栏右上角折叠按钮左侧的纯图标浮动按钮。
                     tooltip"观测"；<1000px 右栏强制关闭时折叠按钮消失，观测按钮
                     落位 right-3 保持任何窗口宽度可达（吸收 0009 曾否决右栏入口
                     的窄窗口零入口问题）。 -->
                <Tooltip text="观测" side="bottom">
                  <button
                    type="button"
                    class="absolute top-2 z-20 inline-flex h-6 w-6 items-center justify-center rounded-[0.5rem] bg-[#fbf4e8] text-stone-500 transition-[background-color,color] duration-300 ease-out hover:cursor-pointer hover:bg-[#f7e3bf] hover:text-stone-900 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70"
                    :class="forceCloseRightSidebar ? 'right-3' : 'right-11'"
                    aria-label="观测"
                    data-testid="workspace-observation-toggle"
                    @click="currentPage = 'telemetry'"
                  >
                    <Activity class="h-3 w-3" />
                  </button>
                </Tooltip>
                <button
                    v-if="!forceCloseRightSidebar"
                    type="button"
                    class="absolute right-3 top-2 z-20 inline-flex h-6 w-6 items-center justify-center rounded-[0.5rem] bg-[#fbf4e8] text-stone-500 transition-[background-color,color] duration-300 ease-out hover:cursor-pointer hover:bg-[#f7e3bf] hover:text-stone-900"
                    :aria-label="rightSidebarOpen ? '隐藏右侧边栏' : '显示右侧边栏'"
                    :title="rightSidebarOpen ? '隐藏右侧边栏' : '显示右侧边栏'"
                    :data-open="rightSidebarOpen ? 'true' : 'false'"
                    data-testid="workspace-right-sidebar-toggle"
                    @click="rightSidebarPreferredOpen = !rightSidebarPreferredOpen"
                  >
                  <ChevronRight v-if="rightSidebarOpen" class="h-4 w-4" />
                  <ChevronLeft v-else class="h-4 w-4" />
                  <span
                    v-if="!rightSidebarOpen && hasActiveRightSidebarContent"
                    class="absolute -right-0.5 -top-0.5 h-2 w-2 rounded-full bg-amber-500 ring-2 ring-[#fdfbf9]"
                    data-testid="right-sidebar-active-dot"
                  />
                </button>
              </div>

              <ConfigPage
                v-else-if="currentPage === 'config'"
                key="page-config"
                v-model:tab="configTab"
                class="h-full"
              />
              <TelemetryPage v-else key="page-telemetry" class="h-full" @navigate="handleSessionNavigate" />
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

<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { storeToRefs } from "pinia";
import { useRuntimeStore } from "@/stores/runtime";
import { usePlanStore } from "@/stores/plan";
import { useGoalStore } from "@/stores/goal";
import { useTeamStore } from "@/stores/team";
import { useJobsStore } from "@/stores/jobs";
import { useWorkspacePanelsStore } from "@/stores/workspace-panels";
import HomeStatusPanel from "@/components/HomeStatusPanel.vue";
import GoalBar from "@/components/GoalBar.vue";
import PlanPanel from "@/components/PlanPanel.vue";
import TeamRosterPanel from "@/components/team/TeamRosterPanel.vue";
import TeamTaskBoardPanel from "@/components/team/TeamTaskBoardPanel.vue";
import SubSessionDrawer from "@/components/team/SubSessionDrawer.vue";
import JobsPanel from "@/components/jobs/JobsPanel.vue";
import JobDetailDrawer from "@/components/jobs/JobDetailDrawer.vue";
import ScrollArea from "@/components/ui/ScrollArea.vue";
import { clearTraceProjectionMemo } from "@/lib/runtime/trace-projection";
import { useCopyFeedback, useTraceProjection } from "@/composables/useTraceProjection";

/**
 * PA-096：右侧栏为纯对话过程面板（状态 / 计划）。
 *
 * - Tools 目录位于配置页（ConfigToolsSection）。
 * - 状态面板消费活跃/最新调用指标，在每次模型调用发生时即时刷新。
 */

const runtimeStore = useRuntimeStore();
const planStore = usePlanStore();
const goalStore = useGoalStore();
const teamStore = useTeamStore();
const jobsStore = useJobsStore();

// Plan 模式与任务在有值时显示（Plan 激活 / 有方案 / 有 todo）
const hasPlanOrTasks = computed(
  () =>
    planStore.mode.active ||
    Boolean(planStore.mode.plan) ||
    planStore.todos.length > 0
);

// 团队在有队友或子智能体运行时显示（含成员数 > 1 或存在本会话 subagentRuns；历史会话也能展开团队面板）
const hasSubagents = computed(() => {
  return (
    teamStore.members.some((m) => m.target !== "lead") ||
    teamStore.members.length > 1 ||
    teamStore.subagentRuns.length > 0 ||
    teamStore.historyAgents.length > 0
  );
});

// 任务看板在有任务时显示
const hasTeamTasks = computed(() => teamStore.tasks.length > 0);

// 后台任务面板在有后台作业时显示
const hasJobs = computed(() => jobsStore.jobs.length > 0);

const hasVisiblePanelsBelowStatus = computed(
  () =>
    goalStore.hasGoal ||
    activePanel.value === "goal" ||
    hasPlanOrTasks.value ||
    hasSubagents.value ||
    hasTeamTasks.value ||
    hasJobs.value
);

const {
  sessionId
} = storeToRefs(runtimeStore);

// C-8：面板开合状态提升为共享 store，供斜杠命令处理器外部驱动。
const workspacePanelsStore = useWorkspacePanelsStore();
const { activePanel } = storeToRefs(workspacePanelsStore);
const { copiedKey, copyText, resetCopy, dispose } = useCopyFeedback();

// 状态面板消费活跃调用指标（liveTurnEnabled: true），每次模型调用产生时即刻更新
const {
  contextDisplayTokens,
  currentContextWindowTokens,
  sessionCacheHitRatio,
  sessionCacheHitTokensTotal,
  sessionModelCallCount,
  sessionOutputTokensTotal,
  sessionToolCallCount,
  sessionTokenGenerationSpeed,
  tokenSpeedCalculationMode,
  tokenSpeedDebugInfo,
  sessionTurnCount,
  showContextUsage
} = useTraceProjection({ liveTurnEnabled: ref(true) });

function togglePlan() {
  workspacePanelsStore.togglePlan();
}

function toggleGoal() {
  workspacePanelsStore.toggleGoal();
}

function toggleRoster() {
  workspacePanelsStore.toggleRoster();
}

function toggleTasks() {
  workspacePanelsStore.toggleTasks();
}

function toggleJobs() {
  workspacePanelsStore.toggleJobs();
}

async function refreshSidebarPanels(sid: string) {
  const normalized = sid?.trim();
  if (!normalized) return;
  // 契约 C5 边界：子会话视图下 `sessionId` 是子会话 id，而团队/计划/目标/作业都挂在
  // **宿主**会话上。若直接把子会话 id 传下去，进入子会话会让团队面板瞬间清空
  // （成员名册没了 → 无法再切成员）。故统一回落到宿主 id。
  const hostId = runtimeStore.subSessionTarget?.parentSessionId?.trim() || normalized;
  await Promise.allSettled([
    planStore.fetchMode(hostId),
    planStore.listTodos(hostId),
    goalStore.fetchGoal(hostId),
    teamStore.fetchTeamOverview(hostId),
    jobsStore.fetchJobs(hostId)
  ]);
  if (
    (planStore.mode.active || Boolean(planStore.mode.plan) || planStore.todos.length > 0) &&
    !workspacePanelsStore.activePanel
  ) {
    workspacePanelsStore.activePanel = "plan";
  }
}

watch(
  sessionId,
  (newSessionId) => {
    resetCopy();
    clearTraceProjectionMemo();
    const normalized = newSessionId?.trim() || null;
    if (normalized) {
      void refreshSidebarPanels(normalized);
    } else {
      void teamStore.fetchTeamOverview(null);
      void jobsStore.fetchJobs(null);
    }
  },
  { immediate: true }
);

// 多 Agent / 任务看板在当前会话首次出现且用户尚未手动选择其他面板时自动展开，避免运行态进度被折叠隐藏。
watch(
  [hasSubagents, hasTeamTasks],
  ([nextSubagents, nextTasks], [prevSubagents, prevTasks]) => {
    if (workspacePanelsStore.activePanel) return;
    if (nextSubagents && !prevSubagents) {
      workspacePanelsStore.activePanel = "roster";
    } else if (nextTasks && !prevTasks) {
      workspacePanelsStore.activePanel = "tasks";
    }
  }
);

onMounted(() => {
  // 在侧边栏顶层托管轮询：即使初始会话无队友/子智能体/后台任务，运行中途新派生时也能及时感知。
  teamStore.startPolling();
  jobsStore.startPolling();
});

onBeforeUnmount(() => {
  teamStore.stopPolling();
  jobsStore.stopPolling();
  dispose();
  clearTraceProjectionMemo();
});
</script>

<template>
  <aside class="flex h-full min-h-0 min-w-0 flex-col overflow-hidden rounded-tl-[0.65rem] border-t border-l border-stone-200/85 bg-[#fbf8f3]/88 shadow-[inset_0_1px_0_rgba(255,255,255,0.75)]">
    <ScrollArea class="min-h-0 flex-1" viewport-class="px-4 py-4">
      <div class="flex min-h-full flex-col gap-3">
        <!-- Wave-15 S1：状态栏「输入」= 当前上下文占用（最近一次模型调用）；S2 会话累计口径保留在 sessionInputTokensTotal。 -->
        <HomeStatusPanel
          :session-id="sessionId"
          :turn-count="sessionTurnCount"
          :model-call-count="sessionModelCallCount"
          :tool-call-count="sessionToolCallCount"
          :copied="copiedKey === 'session-id'"
          :input-tokens-total="contextDisplayTokens"
          :output-tokens-total="sessionOutputTokensTotal"
          :cache-hit-tokens-total="sessionCacheHitTokensTotal"
          :cache-hit-ratio="sessionCacheHitRatio"
          :token-generation-speed="sessionTokenGenerationSpeed"
          :token-speed-calculation-mode="tokenSpeedCalculationMode"
          :speed-debug-info="tokenSpeedDebugInfo"
          :show-context-usage="showContextUsage"
          :context-display-tokens="contextDisplayTokens"
          :context-window-tokens="currentContextWindowTokens"
          :class="hasVisiblePanelsBelowStatus ? 'border-b border-stone-200/70 pb-4' : ''"
          @copy-session-id="copyText('session-id', sessionId)"
        />

        <!-- 目标：位于状态栏下方、计划和任务上方 -->
        <GoalBar
          v-if="goalStore.hasGoal || activePanel === 'goal'"
          :session-id="sessionId"
          :open="activePanel === 'goal' || (!activePanel && goalStore.hasGoal)"
          @toggle="toggleGoal()"
        />

        <!-- 计划与任务：在有值时显示 -->
        <PlanPanel
          v-if="hasPlanOrTasks"
          :session-id="sessionId"
          :open="activePanel === 'plan'"
          @toggle="togglePlan()"
        />

        <!-- 团队：改为「团队」，在有子智能体时才显示 -->
        <TeamRosterPanel
          v-if="hasSubagents"
          :open="activePanel === 'roster'"
          @toggle="toggleRoster()"
        />

        <!-- 任务看板：在有值时显示 -->
        <TeamTaskBoardPanel
          v-if="hasTeamTasks"
          :open="activePanel === 'tasks'"
          @toggle="toggleTasks()"
        />

        <!-- 后台任务：在有后台作业时显示 -->
        <JobsPanel
          v-if="hasJobs"
          :open="activePanel === 'jobs'"
          @toggle="toggleJobs()"
        />
      </div>
    </ScrollArea>

    <SubSessionDrawer
      :target="teamStore.activeSubSession"
      @close="teamStore.closeSubSession()"
    />

    <JobDetailDrawer
      :session-id="jobsStore.currentSessionId"
      :job="jobsStore.activeJob"
      :on-kill="(jobId) => jobsStore.killJob(jobId)"
      @close="jobsStore.closeJobDetail()"
    />
  </aside>
</template>

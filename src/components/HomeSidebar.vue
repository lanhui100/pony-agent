<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, reactive, watch } from "vue";
import { storeToRefs } from "pinia";
import { AlertTriangle, Check, Copy } from "lucide-vue-next";
import { useRuntimeStore } from "@/stores/runtime";
import { usePlanStore } from "@/stores/plan";
import { useGoalStore } from "@/stores/goal";
import { useTeamStore } from "@/stores/team";
import { useJobsStore } from "@/stores/jobs";
import { useWorkspacePanelsStore } from "@/stores/workspace-panels";
import GoalBar from "@/components/GoalBar.vue";
import SidebarTasksPanel from "@/components/SidebarTasksPanel.vue";
import TeamRosterPanel from "@/components/team/TeamRosterPanel.vue";
import SubSessionDrawer from "@/components/team/SubSessionDrawer.vue";
import JobsPanel from "@/components/jobs/JobsPanel.vue";
import JobDetailDrawer from "@/components/jobs/JobDetailDrawer.vue";
import ScrollArea from "@/components/ui/ScrollArea.vue";
import Tooltip from "@/components/ui/Tooltip.vue";
import { useCopyFeedback } from "@/composables/useTraceProjection";

const runtimeStore = useRuntimeStore();
const planStore = usePlanStore();
const goalStore = useGoalStore();
const teamStore = useTeamStore();
const jobsStore = useJobsStore();

const { sessionId } = storeToRefs(runtimeStore);
const hostSessionId = computed(
  () => runtimeStore.subSessionTarget?.parentSessionId?.trim() || sessionId.value
);
const workspacePanelsStore = useWorkspacePanelsStore();
const { activePanel } = storeToRefs(workspacePanelsStore);
const { copiedKey, copyText, resetCopy, dispose } = useCopyFeedback();

// 所有分组默认展开且支持独立折叠（不再互斥折叠）
const collapsed = reactive({
  goal: false,
  tasks: false,
  team: false,
  jobs: false,
});

// 斜杠命令或快捷键驱动 activePanel 时，确保对应分组处于展开态
watch(activePanel, (panel) => {
  if (panel === "goal") collapsed.goal = false;
  else if (panel === "plan" || panel === "tasks") collapsed.tasks = false;
  else if (panel === "roster") collapsed.team = false;
  else if (panel === "jobs") collapsed.jobs = false;
});

// 合并任务区（Plan 模式 / 会话 todo / 团队任务）有任意数据时显示
const hasTasksSection = computed(
  () =>
    planStore.mode.active ||
    Boolean(planStore.mode.plan) ||
    planStore.todos.length > 0 ||
    teamStore.tasks.length > 0
);

// 团队在有队友或子智能体运行时显示（含历史会话记录）
const hasSubagents = computed(() => {
  return (
    teamStore.members.some((m) => m.target !== "lead") ||
    teamStore.members.length > 1 ||
    teamStore.subagentRuns.length > 0 ||
    teamStore.historyAgents.length > 0
  );
});

const hasJobs = computed(() => jobsStore.jobs.length > 0);
const blockDetail = computed(() => runtimeStore.governanceBlockDetail ?? null);

function toggleGoal() {
  collapsed.goal = !collapsed.goal;
}

function toggleTasks() {
  collapsed.tasks = !collapsed.tasks;
}

function toggleTeam() {
  collapsed.team = !collapsed.team;
}

function toggleJobs() {
  collapsed.jobs = !collapsed.jobs;
}

async function refreshSidebarPanels(sid: string) {
  const normalized = sid?.trim();
  if (!normalized) return;
  // 契约 C5 边界：子会话视图下 `sessionId` 是子会话 id，而团队/计划/目标/作业都挂在宿主会话上。
  const hostId = runtimeStore.subSessionTarget?.parentSessionId?.trim() || normalized;
  await Promise.allSettled([
    planStore.fetchMode(hostId),
    planStore.listTodos(hostId),
    goalStore.fetchGoal(hostId),
    teamStore.fetchTeamOverview(hostId),
    jobsStore.fetchJobs(hostId),
  ]);
}

watch(
  sessionId,
  (newSessionId) => {
    resetCopy();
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

onMounted(() => {
  teamStore.startPolling();
  jobsStore.startPolling();
});

onBeforeUnmount(() => {
  teamStore.stopPolling();
  jobsStore.stopPolling();
  dispose();
});
</script>

<template>
  <aside class="flex h-full min-h-0 min-w-0 flex-col overflow-hidden rounded-tl-[0.65rem] border-t border-l border-stone-200/85 bg-[#fbf8f3]/88 shadow-[inset_0_1px_0_rgba(255,255,255,0.75)]">
    <ScrollArea class="min-h-0 flex-1" viewport-class="px-4 py-3.5">
      <div class="flex min-h-full flex-col gap-5">
        <!-- 顶部极简操作条：仅保留右对齐复制会话 ID 按钮 + 用量治理拦截提示 -->
        <div class="space-y-2">
          <div class="flex items-center justify-end">
            <Tooltip :text="copiedKey === 'session-id' ? '已复制会话 ID' : '复制会话 ID'">
              <button
                type="button"
                data-testid="status-copy-session-id"
                class="inline-flex h-6 w-6 cursor-pointer items-center justify-center rounded-md text-stone-400 transition hover:bg-stone-900/[0.05] hover:text-stone-700"
                :aria-label="copiedKey === 'session-id' ? '已复制会话 ID' : '复制会话 ID'"
                @click="copyText('session-id', sessionId)"
              >
                <Check v-if="copiedKey === 'session-id'" class="h-3.5 w-3.5 text-emerald-600" />
                <Copy v-else class="h-3.5 w-3.5" />
              </button>
            </Tooltip>
          </div>

          <div
            v-if="blockDetail"
            class="rounded-[0.4rem] border border-rose-200 bg-rose-50/80 p-2 text-[11px] text-rose-800 space-y-1"
            data-testid="governance-block-banner"
          >
            <div class="flex items-center gap-1.5 font-medium text-rose-900">
              <AlertTriangle class="h-3.5 w-3.5 text-rose-600 shrink-0" />
              <span>已触发用量治理拦截</span>
            </div>
            <div class="leading-relaxed">
              当前消耗 {{ blockDetail.currentText }} / 硬限额 {{ blockDetail.limitText }}
            </div>
            <div class="flex items-center gap-2 pt-0.5">
              <button
                type="button"
                class="text-rose-700 underline hover:text-rose-900"
                data-testid="governance-override-btn"
                @click="(runtimeStore as any)?.overrideGovernanceBlock?.()"
              >
                本次解除拦截
              </button>
            </div>
          </div>
        </div>

        <!-- 固定分区顺序：目标 → 任务 → 团队 → 后台任务（无分隔线，默认展开且独立折叠） -->
        <GoalBar
          v-if="goalStore.hasGoal || activePanel === 'goal'"
          :session-id="hostSessionId"
          :open="!collapsed.goal"
          @toggle="toggleGoal()"
        />

        <SidebarTasksPanel
          v-if="hasTasksSection"
          :session-id="hostSessionId"
          :open="!collapsed.tasks"
          @toggle="toggleTasks()"
        />

        <TeamRosterPanel
          v-if="hasSubagents"
          :open="!collapsed.team"
          @toggle="toggleTeam()"
        />

        <JobsPanel
          v-if="hasJobs"
          :open="!collapsed.jobs"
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

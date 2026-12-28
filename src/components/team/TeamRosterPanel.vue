<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";
import { ChevronRight, Users, ExternalLink } from "lucide-vue-next";
import { useTeamStore } from "@/stores/team";
import { useRuntimeStore } from "@/stores/runtime";
import { shouldUseTeamPreview, TEAM_PREVIEW_MEMBERS } from "@/components/team/team-preview-fixtures";
import type { SubagentRunItem, SubagentRunStatus, TeammateMember, TeammateStatus } from "@/types/team";

defineProps<{ open: boolean }>();
const emit = defineEmits<{ toggle: [] }>();

const teamStore = useTeamStore();
const runtimeStore = useRuntimeStore();
const noticeText = ref<string | null>(null);

// 浏览器 dev 预览兜底：仅当 store 无数据且无 Tauri 运行时时展示预览夹具。
const members = computed(() =>
  teamStore.members.length > 0
    ? teamStore.members
    : shouldUseTeamPreview()
      ? TEAM_PREVIEW_MEMBERS
      : []
);

const subagentRuns = computed(() => teamStore.subagentRuns);

const historyAgents = computed(() => teamStore.historyAgents);
const liveMembers = computed(() => members.value.filter((m) => m.target !== "lead"));
const historyTeammates = computed(() =>
  historyAgents.value.filter((row) => row.kind === "teammate")
);
const historySubagents = computed(() =>
  historyAgents.value.filter((row) => row.kind === "subagent")
);
const historyAcpDelegates = computed(() =>
  historyAgents.value.filter((row) => row.kind === "acpDelegate")
);
const historyOnly = computed(
  () =>
    liveMembers.value.length === 0 &&
    subagentRuns.value.length === 0 &&
    historyAgents.value.length > 0
);

const totalCount = computed(
  () => members.value.length + subagentRuns.value.length + historyAgents.value.length
);

function historyDescription(row: { description?: string | null; name: string }): string {
  return row.description?.trim() || row.name;
}

function historyTeammateRole(row: { role?: string | null; name: string }): string {
  const role = row.role?.trim() ?? "";
  return role && role.toLowerCase() !== row.name.trim().toLowerCase() ? role : "";
}

function memberDotClass(status: TeammateStatus) {
  switch (status) {
    case "running":
      return "bg-emerald-500";
    case "active":
      return "bg-emerald-400";
    case "provisioning":
      return "bg-amber-500";
    case "failed":
      return "bg-rose-400";
    default:
      return "bg-stone-300";
  }
}

function memberStatusLabel(status: TeammateStatus): string {
  switch (status) {
    case "running":
      return "运行中";
    case "active":
      return "活跃";
    case "provisioning":
      return "启动中";
    case "failed":
      return "失败";
    default:
      return "已空闲";
  }
}

function showMemberRole(member: TeammateMember): boolean {
  const role = member.role?.trim() ?? "";
  return Boolean(role) && role.toLowerCase() !== member.name.trim().toLowerCase();
}

function subagentDotClass(status: SubagentRunStatus) {
  switch (status) {
    case "running":
      return "bg-emerald-500";
    case "waiting_approval":
      return "bg-amber-500";
    case "failed":
      return "bg-rose-400";
    case "completed":
    default:
      return "bg-stone-300";
  }
}

function handleMemberClickFromMainView(member: TeammateMember) {
  noticeText.value = null;
  if (member.target === "lead") {
    return;
  }
  if (!member.session_id) {
    noticeText.value = `「${member.name}」尚无独立会话（未成功运行）`;
    return;
  }
  const sameRole =
    member.role && member.role.trim().toLowerCase() === member.name.trim().toLowerCase();
  void runtimeStore.openSubSessionView({
    sessionId: member.session_id,
    parentSessionId: teamStore.currentSessionId ?? runtimeStore.sessionId,
    title: sameRole || !member.role?.trim() ? member.name : `${member.name}（${member.role}）`,
    kind: "teammate",
    status: member.status,
    sendTarget: member.target
  });
}

function handleSubagentClickFromMainView(run: SubagentRunItem) {
  noticeText.value = null;
  void runtimeStore.openSubSessionView({
    sessionId: run.session_id,
    parentSessionId: teamStore.currentSessionId ?? runtimeStore.sessionId,
    title: run.description?.trim() || "子智能体",
    kind: "subagent",
    status: run.status
  });
}

function handleMemberClick(member: TeammateMember) {
  noticeText.value = null;
  if (member.target === "lead") {
    return;
  }
  if (!member.session_id) {
    noticeText.value = `「${member.name}」尚无独立会话（未成功运行）`;
    return;
  }
  const sameRole =
    member.role && member.role.trim().toLowerCase() === member.name.trim().toLowerCase();
  teamStore.openSubSession({
    sessionId: member.session_id,
    title: sameRole || !member.role?.trim() ? member.name : `${member.name}（${member.role}）`,
    kind: "teammate",
    status: member.status,
  });
}

function handleSubagentClick(run: SubagentRunItem) {
  noticeText.value = null;
  teamStore.openSubSession({
    sessionId: run.session_id,
    title: run.description?.trim() || "子智能体",
    kind: "subagent",
    status: run.status,
  });
}

onMounted(() => {
  void teamStore.fetchTeamOverview();
  teamStore.startPolling();
});

onUnmounted(() => {
  teamStore.stopPolling();
});
</script>

<template>
  <section class="collapsible-shell border-b border-stone-200/60 pb-4" :data-open="open">
    <button
      class="flex w-full items-center justify-between gap-3 text-left"
      type="button"
      data-testid="team-roster-toggle"
      @click="emit('toggle')"
    >
      <div class="flex items-center gap-2 text-[11px] uppercase tracking-[0.18em] text-stone-500">
        <Users class="h-3.5 w-3.5" />
        <span>团队</span>
      </div>
      <div class="flex items-center gap-2">
        <span class="text-[10px] leading-[1.2] text-stone-400">{{ totalCount }}</span>
        <ChevronRight
          class="h-3.5 w-3.5 shrink-0 text-stone-300 transition duration-200"
          :class="{ 'rotate-90': open }"
        />
      </div>
    </button>

    <div class="collapsible-body">
      <div class="collapsible-content mt-2 space-y-2">
        <div
          v-if="totalCount === 0"
          class="px-1 text-[10px] leading-5 text-stone-400"
          data-testid="team-roster-empty"
        >
          暂无团队成员或子智能体
        </div>

        <div
          v-else
          class="rounded-[0.55rem] border border-stone-200/80 bg-[#fbf8f3] px-2.5 py-2 space-y-2"
          data-testid="team-roster-list"
        >
          <ul v-if="members.length > 0" class="space-y-1">
            <li
              v-for="member in members"
              :key="member.target"
              data-testid="team-roster-item"
              :data-status="member.status"
            >
              <button
                type="button"
                class="flex w-full items-center gap-1.5 rounded px-1.5 py-1 text-left transition"
                :class="
                  member.target === 'lead'
                    ? 'cursor-default'
                    : 'cursor-pointer hover:bg-stone-200/50'
                "
                :title="member.session_id ? '点击在会话视图里查看该队友（与本会话同样的完整消息流）' : member.target === 'lead' ? '主会话' : '尚无独立会话'"
                @click="handleMemberClickFromMainView(member)"
              >
                <span
                  class="h-1.5 w-1.5 shrink-0 rounded-full transition-colors duration-200"
                  :class="memberDotClass(member.status)"
                  role="img"
                  :aria-label="memberStatusLabel(member.status)"
                />
                <span class="min-w-0 flex-1 truncate text-[11px] leading-4 text-stone-700">
                  {{ member.name }}
                </span>
                <span
                  v-if="showMemberRole(member)"
                  class="shrink-0 text-[10px] uppercase tracking-[0.1em] text-stone-400"
                >
                  {{ member.role }}
                </span>
                <span
                  class="shrink-0 text-[10px]"
                  :class="member.status === 'running' || member.status === 'active' ? 'text-emerald-600' : member.status === 'failed' ? 'text-rose-500' : 'text-stone-400'"
                  data-testid="team-roster-status"
                >
                  {{ memberStatusLabel(member.status) }}
                </span>
                <ExternalLink
                  v-if="member.session_id && member.target !== 'lead'"
                  class="h-2.5 w-2.5 shrink-0 text-stone-400"
                />
              </button>
              <button
                v-if="member.session_id && member.target !== 'lead'"
                type="button"
                class="ml-1 shrink-0 rounded px-1 py-0.5 text-[10px] text-stone-400 transition hover:bg-stone-200/60 hover:text-stone-600"
                title="在侧栏抽屉中快速预览"
                data-testid="team-roster-drawer-preview"
                @click="handleMemberClick(member)"
              >
                预览
              </button>
            </li>
          </ul>

          <div v-if="subagentRuns.length > 0" class="space-y-1" data-testid="subagent-runs-list">
            <div class="px-1.5 text-[10px] uppercase tracking-[0.12em] text-stone-400">
              子智能体
            </div>
            <ul class="space-y-1">
              <li
                v-for="run in subagentRuns"
                :key="run.session_id"
                data-testid="subagent-run-item"
                :data-status="run.status"
              >
                <button
                  type="button"
                  class="flex w-full cursor-pointer items-center gap-1.5 rounded px-1.5 py-1 text-left transition hover:bg-stone-200/50"
                  title="点击在会话视图里查看该子智能体（与本会话同样的完整消息流）"
                  @click="handleSubagentClickFromMainView(run)"
                >
                  <span
                    class="h-1.5 w-1.5 shrink-0 rounded-full transition-colors duration-200"
                    :class="subagentDotClass(run.status)"
                    role="img"
                    :aria-label="run.status"
                  />
                  <span class="min-w-0 flex-1 truncate text-[11px] leading-4 text-stone-700">
                    {{ run.description?.trim() || "子智能体" }}
                  </span>
                  <ExternalLink class="h-2.5 w-2.5 shrink-0 text-stone-400" />
                </button>
                <button
                  type="button"
                  class="ml-1 shrink-0 rounded px-1 py-0.5 text-[10px] text-stone-400 transition hover:bg-stone-200/60 hover:text-stone-600"
                  title="在侧栏抽屉中快速预览"
                  data-testid="subagent-run-drawer-preview"
                  @click="handleSubagentClick(run)"
                >
                  预览
                </button>
              </li>
            </ul>
          </div>

          <template v-if="historyOnly">
            <div
              v-if="historyTeammates.length > 0"
              class="space-y-1"
              data-testid="team-history-teammates"
            >
              <div class="px-1.5 text-[10px] uppercase tracking-[0.12em] text-stone-400">
                队友（历史）
              </div>
              <ul class="space-y-1">
                <li
                  v-for="row in historyTeammates"
                  :key="`teammate-${row.name}`"
                  class="flex items-center gap-1.5 rounded px-1.5 py-1"
                  :data-status="row.status"
                >
                  <span class="h-1.5 w-1.5 shrink-0 rounded-full bg-stone-300" aria-hidden="true" />
                  <span class="min-w-0 flex-1 truncate text-[11px] leading-4 text-stone-700">
                    {{ historyDescription(row) }}
                  </span>
                  <span
                    v-if="historyTeammateRole(row)"
                    class="shrink-0 text-[10px] uppercase tracking-[0.1em] text-stone-400"
                  >
                    （{{ historyTeammateRole(row) }}）
                  </span>
                  <span
                    v-if="row.status === 'failed' && row.error?.trim()"
                    class="min-w-0 shrink truncate text-[10px] leading-4 text-rose-500"
                    :title="row.error"
                  >
                    {{ row.error }}
                  </span>
                </li>
              </ul>
            </div>

            <div
              v-if="historySubagents.length > 0"
              class="space-y-1"
              data-testid="team-history-subagents"
            >
              <div class="px-1.5 text-[10px] uppercase tracking-[0.12em] text-stone-400">
                子智能体（历史）
              </div>
              <ul class="space-y-1">
                <li
                  v-for="row in historySubagents"
                  :key="`subagent-${row.name}`"
                  class="flex items-center gap-1.5 rounded px-1.5 py-1"
                  :data-status="row.status"
                >
                  <span class="h-1.5 w-1.5 shrink-0 rounded-full bg-stone-300" aria-hidden="true" />
                  <span class="min-w-0 flex-1 truncate text-[11px] leading-4 text-stone-700">
                    {{ historyDescription(row) }}
                  </span>
                  <span
                    v-if="row.status === 'failed' && row.error?.trim()"
                    class="min-w-0 shrink truncate text-[10px] leading-4 text-rose-500"
                    :title="row.error"
                  >
                    {{ row.error }}
                  </span>
                </li>
              </ul>
            </div>

            <div
              v-if="historyAcpDelegates.length > 0"
              class="space-y-1"
              data-testid="team-history-acp"
            >
              <div class="px-1.5 text-[10px] uppercase tracking-[0.12em] text-stone-400">
                ACP 委派（历史）
              </div>
              <ul class="space-y-1">
                <li
                  v-for="row in historyAcpDelegates"
                  :key="`acp-${row.name}`"
                  class="flex items-center gap-1.5 rounded px-1.5 py-1"
                  :data-status="row.status"
                >
                  <span class="h-1.5 w-1.5 shrink-0 rounded-full bg-stone-300" aria-hidden="true" />
                  <span class="min-w-0 flex-1 truncate text-[11px] leading-4 text-stone-700">
                    {{ historyDescription(row) }}
                  </span>
                </li>
              </ul>
            </div>
          </template>
        </div>

        <p
          v-if="noticeText"
          class="px-1 text-[10px] leading-4 text-amber-700"
          data-testid="team-roster-notice"
        >
          {{ noticeText }}
        </p>
      </div>
    </div>

  </section>
</template>

<style scoped>
.collapsible-shell > .collapsible-body {
  display: grid;
  grid-template-rows: 0fr;
  min-height: 0;
  opacity: 0;
  overflow: hidden;
  transition:
    grid-template-rows 260ms cubic-bezier(0.2, 0.72, 0.18, 1),
    opacity 180ms ease;
}

.collapsible-shell[data-open="true"] > .collapsible-body {
  grid-template-rows: 1fr;
  min-height: 0;
  opacity: 1;
}

.collapsible-content {
  min-height: 0;
  overflow: hidden;
}
</style>

<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref } from "vue";
import { Bot, ChevronRight, User, Users, Wrench } from "lucide-vue-next";
import { useTeamStore } from "@/stores/team";
import { useRuntimeStore } from "@/stores/runtime";
import { shouldUseTeamPreview, TEAM_PREVIEW_MEMBERS } from "@/components/team/team-preview-fixtures";
import type {
  HistoryAgentKind,
  SubagentRunItem,
  SubagentRunStatus,
  TeammateMember,
  TeammateStatus,
} from "@/types/team";

defineProps<{ open: boolean }>();
const emit = defineEmits<{ toggle: [] }>();

const teamStore = useTeamStore();
const runtimeStore = useRuntimeStore();
const noticeText = ref<string | null>(null);

type RosterItemKind = "teammate" | "subagent" | "acpDelegate";

interface UnifiedRosterItem {
  key: string;
  kind: RosterItemKind;
  name: string;
  role: string;
  status: string;
  sessionId: string | null;
  statusLine: string;
  errorLine: string;
  isHistory: boolean;
  sendTarget?: string;
  rawMember?: TeammateMember;
  rawSubagent?: SubagentRunItem;
}

// 浏览器 dev 预览兜底：仅当 store 无数据且无 Tauri 运行时时展示预览夹具。
const members = computed<TeammateMember[]>(() =>
  teamStore.members.length > 0
    ? teamStore.members
    : shouldUseTeamPreview()
      ? TEAM_PREVIEW_MEMBERS
      : []
);

const liveMembers = computed<TeammateMember[]>(() =>
  members.value.filter((member) => member.target !== "lead")
);

const subagentRuns = computed<SubagentRunItem[]>(() => teamStore.subagentRuns);
const historyAgents = computed(() => teamStore.historyAgents);

const historyOnly = computed(
  () =>
    liveMembers.value.length === 0 &&
    subagentRuns.value.length === 0 &&
    historyAgents.value.length > 0
);

function normalizeRole(role: string | null | undefined, name: string): string {
  const trimmed = role?.trim() ?? "";
  if (!trimmed) return "";
  return trimmed.toLowerCase() === name.trim().toLowerCase() ? "" : trimmed;
}

function groupRank(kind: RosterItemKind): number {
  return kind === "teammate" ? 0 : 1;
}

function statusRank(status: string): number {
  switch (status) {
    case "running":
    case "active":
    case "provisioning":
    case "waiting_approval":
      return 0;
    case "failed":
      return 1;
    case "inactive":
    case "completed":
    case "interrupted":
    default:
      return 2;
  }
}

function toRosterKind(kind: HistoryAgentKind): RosterItemKind {
  return kind;
}

const rosterItems = computed<UnifiedRosterItem[]>(() => {
  const items: UnifiedRosterItem[] = [];

  if (historyOnly.value) {
    for (const row of historyAgents.value) {
      const desc = row.description?.trim() ?? "";
      const err = row.error?.trim() ?? "";
      items.push({
        key: `history-${row.kind}-${row.sessionId ?? row.name}`,
        kind: toRosterKind(row.kind),
        name: row.name,
        role: row.kind === "teammate" ? normalizeRole(row.role, row.name) : "",
        status: row.status,
        sessionId: row.sessionId ?? null,
        statusLine: desc && desc !== row.name ? desc : "",
        errorLine: row.status === "failed" ? err : "",
        isHistory: true,
      });
    }
  } else {
    for (const member of liveMembers.value) {
      const desc = member.description?.trim() ?? "";
      const err = member.last_error?.trim() ?? "";
      items.push({
        key: `teammate-${member.target}`,
        kind: "teammate",
        name: member.name,
        role: normalizeRole(member.role, member.name),
        status: member.status,
        sessionId: member.session_id ?? null,
        statusLine: desc,
        errorLine: err,
        isHistory: false,
        sendTarget: member.target,
        rawMember: member,
      });
    }

    for (const run of subagentRuns.value) {
      const label = run.description?.trim() || "后台代理";
      const err = run.error?.trim() ?? "";
      items.push({
        key: `subagent-${run.session_id}`,
        kind: "subagent",
        name: label,
        role: "",
        status: run.status,
        sessionId: run.session_id,
        statusLine: "",
        errorLine: err,
        isHistory: false,
        rawSubagent: run,
      });
    }
  }

  return items.sort((a, b) => {
    const groupDelta = groupRank(a.kind) - groupRank(b.kind);
    if (groupDelta !== 0) return groupDelta;
    return statusRank(a.status) - statusRank(b.status);
  });
});

const totalCount = computed(() => rosterItems.value.length);

function isItemSelected(item: UnifiedRosterItem): boolean {
  return Boolean(item.sessionId && runtimeStore.subSessionTarget?.sessionId === item.sessionId);
}

function dotClass(status: string): string {
  switch (status as TeammateStatus | SubagentRunStatus) {
    case "running":
      return "bg-emerald-500 animate-pulse";
    case "active":
      return "bg-emerald-500";
    case "provisioning":
    case "waiting_approval":
      return "bg-amber-500 animate-pulse";
    case "failed":
      return "bg-rose-500";
    case "inactive":
    case "completed":
    case "interrupted":
    default:
      return "bg-stone-300";
  }
}

function statusLabel(status: string): string {
  switch (status as TeammateStatus | SubagentRunStatus) {
    case "running":
      return "运行中";
    case "active":
      return "活跃";
    case "provisioning":
      return "启动中";
    case "waiting_approval":
      return "待审批";
    case "failed":
      return "异常";
    case "completed":
      return "已完成";
    case "interrupted":
      return "已中断";
    case "inactive":
    default:
      return "空闲";
  }
}

function statusTextClass(status: string): string {
  switch (status as TeammateStatus | SubagentRunStatus) {
    case "running":
      return "text-emerald-700";
    case "active":
      return "text-emerald-600";
    case "provisioning":
    case "waiting_approval":
      return "text-amber-700";
    case "failed":
      return "text-rose-600";
    default:
      return "text-stone-400";
  }
}

function handleCardClick(item: UnifiedRosterItem) {
  noticeText.value = null;

  if (item.isHistory) {
    noticeText.value = `「${item.name}」为历史记录，暂无独立会话`;
    return;
  }

  if (item.kind === "teammate" && item.rawMember) {
    const member = item.rawMember;
    if (member.target === "lead") {
      return;
    }
    if (!member.session_id) {
      noticeText.value = `「${member.name}」尚无独立会话（未成功运行）`;
      return;
    }
    const role = normalizeRole(member.role, member.name);
    void runtimeStore.openSubSessionView({
      sessionId: member.session_id,
      parentSessionId:
        teamStore.currentSessionId ??
        runtimeStore.subSessionTarget?.parentSessionId ??
        runtimeStore.sessionId,
      title: role ? `${member.name}（${role}）` : member.name,
      kind: "teammate",
      status: member.status,
      sendTarget: member.target,
    });
    return;
  }

  if (item.kind === "subagent" && item.rawSubagent) {
    const run = item.rawSubagent;
    if (!run.session_id) {
      noticeText.value = `「${item.name}」尚无独立会话（未成功运行）`;
      return;
    }
    void runtimeStore.openSubSessionView({
      sessionId: run.session_id,
      parentSessionId:
        teamStore.currentSessionId ??
        runtimeStore.subSessionTarget?.parentSessionId ??
        runtimeStore.sessionId,
      title: run.description?.trim() || item.name,
      kind: "subagent",
      status: run.status,
    });
    return;
  }

  if (!item.sessionId) {
    noticeText.value = `「${item.name}」尚无独立会话（未成功运行）`;
  }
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
  <section class="collapsible-shell" :data-open="open" data-testid="team-roster-section">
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
        <span class="tabular-nums text-[10px] leading-[1.2] text-stone-400">{{ totalCount }}</span>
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
          暂无团队成员
        </div>

        <div v-else class="space-y-1.5" data-testid="team-roster-list">
          <button
            v-for="item in rosterItems"
            :key="item.key"
            type="button"
            data-testid="team-roster-card"
            :data-kind="item.kind"
            :data-status="item.status"
            :data-selected="isItemSelected(item) ? 'true' : 'false'"
            class="w-full cursor-pointer rounded-lg border px-2.5 py-2 text-left transition-[background-color,border-color,box-shadow] duration-150"
            :class="
              isItemSelected(item)
                ? 'bg-white border-stone-400/60 shadow-[0_1px_3px_rgba(47,38,29,0.06)]'
                : 'bg-transparent border-stone-300/60 hover:bg-stone-900/[0.035]'
            "
            @click="handleCardClick(item)"
          >
            <div class="flex items-center justify-between gap-2">
              <div class="flex min-w-0 items-center gap-1.5">
                <span
                  class="h-1.5 w-1.5 shrink-0 rounded-full"
                  :class="dotClass(item.status)"
                  role="img"
                  :aria-label="statusLabel(item.status)"
                />
                <User
                  v-if="item.kind === 'teammate'"
                  class="h-3 w-3 shrink-0 text-stone-500"
                />
                <Bot v-else class="h-3 w-3 shrink-0 text-stone-400" />
                <span
                  class="truncate text-[12px]"
                  :class="
                    item.kind === 'teammate'
                      ? 'font-medium text-stone-800'
                      : 'font-normal text-stone-700'
                  "
                >
                  {{ item.name }}
                </span>
                <span
                  v-if="item.kind === 'teammate' && item.role"
                  data-testid="team-member-role-badge"
                  class="shrink-0 rounded bg-stone-900/[0.055] px-1.5 py-0.5 text-[10px] leading-none text-stone-500"
                >
                  {{ item.role }}
                </span>
              </div>
              <div class="flex shrink-0 items-center gap-1.5">
                <span
                  class="text-[10px]"
                  :class="statusTextClass(item.status)"
                  data-testid="team-roster-status"
                >
                  {{ statusLabel(item.status) }}
                </span>
              </div>
            </div>

            <div
              v-if="item.statusLine"
              class="mt-1.5 flex items-center gap-1.5 pl-3 text-[11px] leading-[1.45] text-stone-400"
            >
              <Wrench class="h-2.5 w-2.5 shrink-0 text-stone-400" />
              <span class="truncate">{{ item.statusLine }}</span>
            </div>
            <div
              v-if="item.errorLine"
              class="mt-0.5 truncate pl-3 text-[11px] leading-[1.45] text-rose-600/90"
            >
              {{ item.errorLine }}
            </div>
          </button>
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

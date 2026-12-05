<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { Blocks, RefreshCw, ShieldAlert } from "lucide-vue-next";
import { usePluginStore } from "@/stores/plugins";
import { isSafePluginEntryUrl, sanitizeSandboxPolicy } from "@/lib/plugins/slot-security";
import type { PluginUiPlacement, ResolvedPluginUiSlot } from "@/types/plugin";

const props = withDefaults(
  defineProps<{
    placement?: PluginUiPlacement;
    /** 可选外部注入（测试或父级缓存场景）；省略时经 `usePluginStore()` 拉取受信任槽位。 */
    slots?: ResolvedPluginUiSlot[] | null;
  }>(),
  {
    placement: undefined,
    slots: null,
  }
);

const pluginStore = usePluginStore();
const activeSlotKey = ref<string | null>(null);

function slotKey(slot: ResolvedPluginUiSlot): string {
  return `${slot.pluginName}::${slot.slotId}`;
}

const loading = computed(() => (props.slots === null ? pluginStore.loading : false));
const errorMessage = computed(() => (props.slots === null ? pluginStore.errorMessage : null));

const visibleSlots = computed<ResolvedPluginUiSlot[]>(() => {
  const source = props.slots ?? pluginStore.slots;
  return props.placement ? source.filter((s) => s.placement === props.placement) : source;
});

const activeSlot = computed<ResolvedPluginUiSlot | null>(() => {
  const list = visibleSlots.value;
  if (list.length === 0) {
    return null;
  }
  if (activeSlotKey.value) {
    const found = list.find((s) => slotKey(s) === activeSlotKey.value);
    if (found) {
      return found;
    }
  }
  return list[0];
});

async function refreshSlots() {
  if (props.slots !== null) {
    return;
  }
  await pluginStore.refreshSlots();
}

onMounted(() => {
  if (props.slots === null) {
    void refreshSlots();
  }
});
</script>

<template>
  <section class="flex h-full flex-col gap-2 text-xs text-stone-700" data-testid="plugin-ui-slot-panel">
    <header class="flex items-center justify-between border-b border-stone-200/80 pb-1.5">
      <div class="flex items-center gap-1.5 font-medium text-stone-800">
        <Blocks class="h-3.5 w-3.5 text-stone-500" />
        <span>插件扩展面板</span>
      </div>
      <button
        v-if="props.slots === null"
        type="button"
        class="inline-flex items-center gap-1 rounded px-1.5 py-0.5 text-[11px] text-stone-500 transition hover:bg-stone-100 hover:text-stone-700"
        :disabled="loading"
        data-testid="plugin-ui-slot-refresh"
        @click="refreshSlots"
      >
        <RefreshCw class="h-3 w-3" :class="{ 'animate-spin': loading }" />
        刷新
      </button>
    </header>

    <div
      v-if="errorMessage"
      class="flex items-center gap-1.5 rounded border border-red-200 bg-red-50 px-2.5 py-2 text-[11px] text-red-700"
      data-testid="plugin-ui-slot-error"
    >
      <ShieldAlert class="h-3.5 w-3.5 shrink-0" />
      <span>{{ errorMessage }}</span>
    </div>

    <div
      v-else-if="visibleSlots.length === 0"
      class="rounded border border-dashed border-stone-200 px-3 py-4 text-center text-[11px] text-stone-400"
      data-testid="plugin-ui-slot-empty"
    >
      当前无已启用的受信任插件 UI 槽位
    </div>

    <template v-else-if="activeSlot">
      <div class="flex flex-wrap items-center gap-1" role="tablist">
        <button
          v-for="slot in visibleSlots"
          :key="slotKey(slot)"
          type="button"
          role="tab"
          :aria-selected="slotKey(slot) === slotKey(activeSlot)"
          class="rounded-md border px-2 py-1 text-[11px] font-medium transition"
          :class="
            slotKey(slot) === slotKey(activeSlot)
              ? 'border-stone-400 bg-stone-100 text-stone-900'
              : 'border-stone-200 bg-white text-stone-500 hover:text-stone-800'
          "
          :data-testid="`plugin-slot-tab-${slot.pluginName}-${slot.slotId}`"
          @click="activeSlotKey = slotKey(slot)"
        >
          {{ slot.title }}
        </button>
      </div>

      <div class="flex items-center justify-between text-[11px] text-stone-400">
        <span>{{ activeSlot.pluginName }}@{{ activeSlot.pluginVersion }}</span>
        <span class="font-mono" data-testid="plugin-slot-fingerprint">
          sha256:{{ activeSlot.manifestSha256.slice(0, 12) }}
        </span>
      </div>

      <iframe
        v-if="isSafePluginEntryUrl(activeSlot.entryUrl)"
        :src="activeSlot.entryUrl"
        :title="`${activeSlot.pluginName}: ${activeSlot.title}`"
        :sandbox="sanitizeSandboxPolicy(activeSlot.sandboxPolicy)"
        referrerpolicy="no-referrer"
        class="min-h-[260px] w-full flex-1 rounded-md border border-stone-200 bg-white"
        data-testid="plugin-slot-iframe"
      />
      <div
        v-else
        class="flex items-center gap-1.5 rounded border border-amber-200 bg-amber-50 px-2.5 py-2 text-[11px] text-amber-800"
        data-testid="plugin-slot-blocked-url"
      >
        <ShieldAlert class="h-3.5 w-3.5 shrink-0" />
        <span>已拦截不受信任的插件入口地址：{{ activeSlot.entryUrl }}</span>
      </div>
    </template>
  </section>
</template>

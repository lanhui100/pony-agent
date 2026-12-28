<script setup lang="ts">
import { computed, onBeforeUnmount, watch } from "vue";
import { AlertTriangle, Plus, RefreshCw, Search, X } from "lucide-vue-next";
import Button from "@/components/ui/Button.vue";

const props = defineProps<{
  open: boolean;
  catalogSearch: string;
  catalogLoading: boolean;
  catalogError: string | null;
  catalogIds: string[];
  filteredCatalogIds: string[];
  selectedCatalogIds: string[];
  canAddSelectedCatalogModels: boolean;
  saving: boolean;
  providerName: string;
  iconActionClass: string;
}>();

const emit = defineEmits<{
  "update:open": [value: boolean];
  "update:catalogSearch": [value: string];
  refresh: [];
  toggleSelectAll: [];
  toggleSelect: [id: string];
  addSelected: [];
  manualCreate: [];
}>();
const filteredSelectedCount = computed(
  () => props.filteredCatalogIds.filter((id) => props.selectedCatalogIds.includes(id)).length,
);
const allFilteredSelected = computed(
  () => props.filteredCatalogIds.length > 0 && filteredSelectedCount.value === props.filteredCatalogIds.length,
);

function handleEscapeKey(event: KeyboardEvent) {
  if (event.key === "Escape" && props.open) {
    event.preventDefault();
    event.stopPropagation();
    emit("update:open", false);
  }
}

watch(
  () => props.open,
  (isOpen) => {
    if (typeof window === "undefined") return;
    if (isOpen) {
      window.addEventListener("keydown", handleEscapeKey);
    } else {
      window.removeEventListener("keydown", handleEscapeKey);
    }
  },
  { immediate: true }
);

onBeforeUnmount(() => {
  if (typeof window !== "undefined") {
    window.removeEventListener("keydown", handleEscapeKey);
  }
});
</script>

<template>
  <Teleport to="body">
    <!-- 点击“添加模型”弹窗：获取并展示该 provider 下所有模型，支持多选批量添加 -->
    <div
      v-if="open"
      class="fixed inset-0 z-50 flex items-center justify-center bg-stone-950/40 p-4 backdrop-blur-xs"
      data-testid="model-catalog-modal"
      @click.self="emit('update:open', false)"
    >
      <div
        class="flex max-h-[85vh] w-full max-w-lg flex-col overflow-hidden rounded-[0.55rem] bg-white p-4 shadow-xl ring-1 ring-stone-900/10"
        role="dialog"
        aria-modal="true"
        aria-labelledby="catalog-modal-title"
      >
        <div class="flex items-center justify-between pb-3">
          <div>
            <h3 id="catalog-modal-title" class="text-sm font-semibold text-stone-950">
              添加模型
            </h3>
            <p class="mt-0.5 text-[11px] text-stone-500">
              从提供商「{{ providerName }}」获取远程可用模型列表，勾选后批量添加
            </p>
          </div>
          <div class="flex items-center gap-1">
            <button
              type="button"
              :class="iconActionClass"
              :disabled="catalogLoading"
              aria-label="刷新模型列表"
              title="重新获取模型列表"
              data-testid="model-catalog-modal-refresh"
              @click="emit('refresh')"
            >
              <RefreshCw class="h-3.5 w-3.5" :class="catalogLoading ? 'animate-spin' : ''" />
            </button>
            <button
              type="button"
              :class="iconActionClass"
              aria-label="关闭"
              data-testid="model-catalog-modal-close"
              @click="emit('update:open', false)"
            >
              <X class="h-4 w-4" />
            </button>
          </div>
        </div>

        <!-- 错误提示 -->
        <div
          v-if="catalogError"
          class="mb-3 flex items-start gap-2 rounded-[0.35rem] bg-rose-50/90 px-3 py-2 text-[12px] text-rose-800"
          data-testid="model-catalog-modal-error"
        >
          <AlertTriangle class="mt-0.5 h-3.5 w-3.5 shrink-0 text-rose-600" />
          <span>{{ catalogError }}</span>
        </div>

        <!-- 搜索与全选工具栏 -->
        <div class="flex items-center gap-2 pb-2">
          <div class="relative min-w-0 flex-1">
            <Search class="absolute left-2.5 top-1/2 h-3.5 w-3.5 -translate-y-1/2 text-stone-400" />
            <input
              :value="catalogSearch"
              placeholder="搜索模型 ID..."
              class="h-8 w-full rounded-[0.35rem] bg-stone-100/80 pl-8 pr-2 text-xs text-stone-900 outline-none transition focus:bg-white focus:ring-1 focus:ring-stone-300"
              data-testid="model-catalog-modal-search"
              @input="emit('update:catalogSearch', ($event.target as HTMLInputElement).value)"
            />
          </div>
          <button
            v-if="filteredCatalogIds.length > 0"
            type="button"
            class="shrink-0 cursor-pointer rounded-[0.35rem] px-2 py-1 text-[11px] font-medium text-stone-600 transition hover:bg-stone-100 hover:text-stone-900"
            data-testid="model-catalog-modal-select-all"
            @click="emit('toggleSelectAll')"
          >
            {{ allFilteredSelected ? "取消全选" : "全选" }}
          </button>
          <span class="shrink-0 text-[11px] text-stone-400">
            已选 {{ filteredSelectedCount }}/{{ filteredCatalogIds.length }}
          </span>
        </div>

        <!-- 模型列表滚动区 -->
        <div class="min-h-0 flex-1 overflow-y-auto rounded-[0.35rem] border border-stone-200/80 p-1">
          <div v-if="catalogLoading && catalogIds.length === 0" class="flex flex-col items-center justify-center py-12 text-xs text-stone-400">
            <RefreshCw class="mb-2 h-5 w-5 animate-spin text-stone-400" />
            <span>正在获取模型列表...</span>
          </div>
          <div v-else-if="filteredCatalogIds.length === 0" class="py-10 text-center text-xs text-stone-400">
            {{ catalogIds.length === 0 ? "暂未获取到模型，请检查配置后点击右上角刷新" : "未找到匹配的模型" }}
          </div>
          <div v-else class="space-y-0.5">
            <label
              v-for="id in filteredCatalogIds"
              :key="id"
              class="flex cursor-pointer items-center gap-2.5 rounded px-2.5 py-1.5 font-mono text-[12px] text-stone-800 transition hover:bg-stone-100"
              :class="selectedCatalogIds.includes(id) ? 'bg-[#f7e3bf]/40' : ''"
            >
              <input
                type="checkbox"
                class="accent-stone-900"
                :checked="selectedCatalogIds.includes(id)"
                :data-testid="`model-catalog-modal-option-${id}`"
                @change="emit('toggleSelect', id)"
              />
              <span class="truncate">{{ id }}</span>
            </label>
          </div>
        </div>

        <!-- 底部操作按钮 -->
        <div class="mt-3 flex items-center justify-between gap-2 border-t border-stone-100 pt-3">
          <Button
            size="sm"
            variant="ghost"
            data-testid="model-catalog-modal-manual-create"
            @click="emit('manualCreate')"
          >
            手动配置单个模型
          </Button>
          <div class="flex gap-2">
            <Button
              size="sm"
              variant="ghost"
              data-testid="model-catalog-modal-cancel"
              @click="emit('update:open', false)"
            >
              取消
            </Button>
            <Button
              size="sm"
              variant="secondary"
              :disabled="!canAddSelectedCatalogModels || saving || catalogLoading"
              data-testid="model-catalog-modal-add"
              @click="emit('addSelected')"
            >
              <Plus class="mr-1 h-3.5 w-3.5" />
              添加选中的 {{ selectedCatalogIds.length }} 个模型
            </Button>
          </div>
        </div>
      </div>
    </div>
  </Teleport>
</template>

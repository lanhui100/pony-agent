<script setup lang="ts">
import {
  AlertTriangle,
  Check,
  ChevronDown,
  Info,
  Pencil,
  Plus,
  RefreshCw,
  Save,
  Search,
  Trash2,
  X,
} from "lucide-vue-next";
import InfoTip from "@/components/InfoTip.vue";
import Button from "@/components/ui/Button.vue";
import ConfirmPopover from "@/components/ui/ConfirmPopover.vue";
import Input from "@/components/ui/Input.vue";
import ScrollArea from "@/components/ui/ScrollArea.vue";
import Tooltip from "@/components/ui/Tooltip.vue";
import ProviderCatalogModal from "@/components/provider-config/ProviderCatalogModal.vue";
import { useProviderConfigEditor } from "@/components/provider-config/useProviderConfigEditor";

const {
  error,
  loading,
  notice,
  providers,
  saving,
  providerSectionOpen,
  modelSectionOpen,
  expandedModelId,
  modelCreateOpen,
  modelSaveSucceeded,
  toastMessage,
  editorState,
  providerForm,
  catalogSearch,
  selectedCatalogIds,
  catalogPanelOpen,
  catalogModalOpen,
  catalogLoading,
  catalogError,
  catalogIds,
  modelForm,
  inputCapabilityOptions,
  outputCapabilityOptions,
  endpointOrder,
  protocolBadgeLabel,
  ICON_ACTION_CLASS,
  HOVER_ACTIONS_CLASS,
  CONTEXT_TOKEN_PRESETS,
  MAX_OUTPUT_TOKEN_PRESETS,
  MODEL_TIER_OPTIONS,
  MODEL_NOTE_MAX_CHARS,
  formatModelTierLabel,
  effectiveModelTierLabel,
  smartRouteOverviewOpen,
  smartRouteEntries,
  isModelInDelegationPool,
  toggleModelDelegationPool,
  formatTokenUnit,
  isProviderEntity,
  isCreateMode,
  detailProvider,
  detailModel,
  providerEnabledProtocols,
  modelsReferencingDisabledProtocols,
  resolvedModelBaseUrl,
  filteredCatalogIds,
  canAddSelectedCatalogModels,
  canDeleteProvider,
  modelActionsIdle,
  canEditProvider,
  isEditingProvider,
  isEditingModel,
  canSaveProvider,
  canSaveModel,
  headerTitle,
  headerDescription,
  providerAdvancedOpen,
  modelAdvancedOpen,
  defaultBaseUrlFor,
  createDefaultCapabilities,
  toggleProviderProtocol,
  fetchModelCatalog,
  toggleCatalogPanel,
  toggleCatalogSelection,
  toggleSelectAllCatalog,
  openCatalogModal,
  addSelectedCatalogModels,
  toggleProviderSection,
  toggleModelSection,
  toggleModelRow,
  beginViewProvider,
  beginCreateProvider,
  beginEditProvider,
  beginCreateModel,
  beginEditModel,
  cancelEditing,
  saveProviderForm,
  removeCurrentProvider,
  saveModelForm,
  removeModelById,
  toggleCapability,
} = useProviderConfigEditor();

defineExpose({
  openCatalogModal,
  catalogModalOpen,
});
</script>

<template>
  <section class="grid h-full min-h-0 gap-3 lg:grid-cols-[290px_minmax(0,1fr)]">
    <aside class="flex min-h-0 flex-col overflow-hidden rounded-[0.55rem] bg-orange-100/50 p-3">
      <div class="flex items-center justify-between gap-2">
        <div>
          <div class="text-sm font-semibold text-stone-900">提供商</div>
          <div class="text-[11px] text-stone-500">管理协议接入与模型挂载</div>
        </div>
        <Button size="sm" variant="ghost" class="shrink-0" data-testid="provider-create-open" @click="beginCreateProvider()">
          <Plus class="mr-1 h-3.5 w-3.5" />
          新增提供商
        </Button>
      </div>

      <!-- ADR 0013：左列为纯选择列表（不可折叠）——点击即选中，右侧双折叠区跟随切换。 -->
      <ScrollArea class="mt-3 min-h-0 flex-1" viewport-class="h-full w-full pr-1">
        <div class="space-y-1.5">
          <button
            v-for="provider in providers"
            :key="provider.id"
            type="button"
            class="flex w-full items-center justify-between gap-2 rounded-[0.35rem] px-2.5 py-2 text-left transition hover:bg-white/74 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70"
            :class="
              !isCreateMode && detailProvider?.id === provider.id
                ? 'bg-white/90'
                : 'bg-white/30'
            "
            :data-testid="`provider-list-item-${provider.id}`"
            @click="beginViewProvider(provider.id, true)"
          >
            <span class="min-w-0 truncate text-sm font-medium text-stone-950">
              {{ provider.name || "未命名提供商" }}
            </span>
            <!-- 迭代四：协议与模型数徽标同行尾部显示，不再换行堆叠；D1 徽标直显规范名短标签 -->
            <span class="flex shrink-0 items-center gap-1">
              <span
                v-for="protocol in provider.supportedProtocols"
                :key="protocol"
                class="rounded-[0.2rem] bg-white/40 px-1.5 py-[1px] font-mono text-[9px] leading-[1.4] text-stone-400/80"
                :title="protocol"
              >
                {{ protocolBadgeLabel(protocol) }}
              </span>
              <span class="inline-flex items-center justify-center rounded-full bg-stone-200/60 px-1.5 text-[9px] font-medium leading-[1.4] text-stone-400">
                {{ provider.models.length }}
              </span>
            </span>
          </button>
        </div>
      </ScrollArea>
    </aside>

    <section class="flex min-h-0 min-w-0 flex-col overflow-hidden rounded-[0.55rem] px-3 py-3.5 sm:px-4">
      <div v-if="loading" class="rounded-[0.45rem] bg-white/70 px-3.5 py-3 text-sm text-stone-500">
        正在读取配置...
      </div>

      <template v-else>
        <div class="pb-2">
          <h2 class="text-lg font-semibold tracking-[-0.02em] text-stone-950">{{ headerTitle }}</h2>
          <p class="mt-1 text-[12px] leading-5 text-stone-500">{{ headerDescription }}</p>
        </div>

        <ScrollArea class="min-h-0 flex-1" viewport-class="h-full w-full pr-1">
          <div class="space-y-2 pb-1">
            <!-- 保存结果反馈置于区块顶部：动作条在各 section 头部，反馈若沉底会滚出视口。 -->
            <div v-if="notice" class="rounded-[0.45rem] bg-amber-50/85 px-3.5 py-3 text-sm text-amber-950">
              {{ notice }}
            </div>
            <div v-if="error" class="rounded-[0.45rem] bg-rose-50/90 px-3.5 py-3 text-sm text-rose-800">
              {{ error }}
            </div>

            <!-- ─── 一级折叠区 1/2：提供商详情（ADR 0013） ───────────────── -->
            <section
              class="rounded-[0.55rem] bg-white/72 px-3.5 py-2"
              data-testid="provider-detail-section"
            >
              <!-- D8：整行为折叠 trigger，编辑态不再锁定——收起即取消编辑；
                   D9：空闲态动作簇 hover/focus-within 显隐（容器需 group 供 group-hover 生效）。 -->
              <div
                class="group -mx-1 flex min-h-[1.75rem] cursor-pointer items-center justify-between gap-2 rounded-[0.35rem] px-1"
                :title="isEditingProvider ? '收起将放弃未保存的修改' : undefined"
                data-testid="provider-detail-header"
                @click="toggleProviderSection()"
              >
                <button
                  type="button"
                  class="flex min-w-0 cursor-pointer flex-1 items-center gap-1 bg-transparent text-left outline-none"
                  :aria-expanded="providerSectionOpen"
                  aria-controls="provider-detail-body"
                  :aria-label="providerSectionOpen ? '收起提供商详情' : '展开提供商详情'"
                  data-testid="provider-detail-toggle"
                >
                  <ChevronDown
                    class="h-3.5 w-3.5 shrink-0 text-stone-400 transition-transform duration-200 motion-reduce:transition-none"
                    :class="providerSectionOpen ? 'rotate-180' : ''"
                  />
                  <span class="truncate text-sm font-semibold text-stone-950">提供商详情</span>
                </button>

                <!-- 空闲动作簇：hover 显隐；编辑动作簇：常显（保存不可见即死状态）。 -->
                <div v-if="!isEditingProvider" :class="HOVER_ACTIONS_CLASS" @click.stop>
                  <Tooltip v-if="canEditProvider && detailProvider" text="编辑" side="top">
                    <button
                      type="button"
                      :class="ICON_ACTION_CLASS"
                      aria-label="编辑提供商"
                      data-testid="provider-edit-open"
                      @click="beginEditProvider(detailProvider.id)"
                    >
                      <Pencil class="h-3.5 w-3.5" />
                    </button>
                  </Tooltip>
                  <Tooltip v-if="canDeleteProvider" text="删除" side="top">
                    <ConfirmPopover
                      :title="`删除提供商「${detailProvider?.name || detailProvider?.id || '当前提供商'}」？`"
                      description="此操作不可撤销。"
                      side="bottom"
                      align="end"
                      @confirm="removeCurrentProvider()"
                    >
                      <button type="button" :class="ICON_ACTION_CLASS" aria-label="删除提供商">
                        <Trash2 class="h-3.5 w-3.5" />
                      </button>
                    </ConfirmPopover>
                  </Tooltip>
                </div>
                <div v-else class="flex shrink-0 items-center gap-0.5" @click.stop>
                  <Button size="sm" variant="ghost" data-testid="provider-edit-cancel" @click="cancelEditing()">取消</Button>
                  <Button v-if="canSaveProvider" size="sm" variant="secondary" data-testid="provider-save" @click="saveProviderForm()">
                    <Save class="mr-1 h-4 w-4" />
                    {{ saving ? "保存中..." : "保存" }}
                  </Button>
                </div>
              </div>

              <!-- 平滑折叠：grid-rows 0fr↔1fr 过渡。行高用内联 style 表达，避免依赖
                   Tailwind 任意值类的生成时机；内容常挂载避免布局突跳。 -->
              <div
                id="provider-detail-body"
                class="grid overflow-hidden transition-[grid-template-rows] duration-300 ease-out motion-reduce:transition-none"
                :style="{ gridTemplateRows: providerSectionOpen ? '1fr' : '0fr' }"
                :aria-hidden="!providerSectionOpen"
                :data-open="providerSectionOpen ? 'true' : 'false'"
                data-testid="provider-detail-body"
              >
                <div class="min-h-0">
                  <div class="pt-2">
                    <div class="config-form space-y-2">
                  <!-- P1 修复（review A）：守卫用 isEditingProvider 而非全局 isEditing，
                       防止模型编辑/新增态把陈旧 providerForm 泄漏渲染进提供商区。 -->
                  <template v-if="isEditingProvider">
                <div class="rounded-[0.45rem] bg-white/72 px-3.5 py-3">
                  <!-- D5（迭代五·排版修订）：统一「标签列 | 控件列」网格——左标签定宽右对齐，
                       控件列同起点等宽，既不拥挤也不散排；与全页"字段名+值同行"语言一致。 -->
                  <div class="grid grid-cols-[minmax(56px,auto)_minmax(0,1fr)] items-center gap-x-4 gap-y-2.5">
                    <label class="contents">
                      <span class="text-[11px] text-stone-500">名称</span>
                      <Input :model-value="providerForm.name" placeholder="例如：OpenRouter" @update:model-value="providerForm.name = $event" />
                    </label>

                    <div class="contents">
                      <span class="self-center text-[11px] text-stone-500">协议</span>
                      <div class="flex min-w-0 flex-wrap items-center gap-1.5" role="group" aria-label="协议">
                        <button
                          v-for="protocol in endpointOrder"
                          :key="protocol"
                          type="button"
                          class="cursor-pointer rounded-full px-2.5 py-1 font-mono text-[11px] leading-[1.4] transition"
                          :class="
                            providerForm.endpoints[protocol].enabled
                              ? 'bg-stone-900 text-white'
                              : 'bg-white/85 text-stone-500 ring-1 ring-stone-200/80 hover:bg-[#f7e3bf] hover:text-stone-900'
                          "
                          :aria-pressed="providerForm.endpoints[protocol].enabled"
                          :data-testid="`provider-protocol-badge-${protocol}`"
                          :title="providerForm.endpoints[protocol].enabled ? '已启用，点击关闭' : '点击启用'"
                          @click="toggleProviderProtocol(protocol)"
                        >
                          {{ protocol }}
                        </button>
                        <InfoTip text="选择即代表开启该协议；各协议 Base URL 在下方高级设置中维护，认证方式由协议自动推导。" />
                      </div>
                    </div>

                    <label class="contents">
                      <span class="text-[11px] text-stone-500">密钥</span>
                      <Input
                        :model-value="providerForm.apiKeyValue"
                        type="password"
                        placeholder="API Key，输入后保存即可"
                        @update:model-value="providerForm.apiKeyValue = $event"
                      />
                    </label>

                    <!-- 关徽警示：对齐到控件列 -->
                    <p
                      v-if="modelsReferencingDisabledProtocols > 0"
                      class="col-start-2 rounded-[0.35rem] bg-amber-50/90 px-2.5 py-1.5 text-[11px] leading-4 text-amber-900"
                      data-testid="provider-badge-off-warning"
                    >
                      {{ modelsReferencingDisabledProtocols }} 个模型正在使用被关闭的协议，保存后将回落主协议。
                    </p>
                  </div>

                  <!-- 高级设置独立分区：分隔线 + 折叠头 + 同构网格的 Base URL 行 -->
                  <div class="mt-2 border-t border-stone-200/60 pt-2">
                    <button
                      type="button"
                      class="inline-flex cursor-pointer items-center gap-1 rounded text-[11px] text-stone-500 transition hover:text-stone-900 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70"
                      data-testid="provider-advanced-toggle"
                      :aria-expanded="providerAdvancedOpen"
                      @click="providerAdvancedOpen = !providerAdvancedOpen"
                    >
                      <ChevronDown
                        class="h-3 w-3 shrink-0 transition-transform duration-200 motion-reduce:transition-none"
                        :class="providerAdvancedOpen ? 'rotate-180' : ''"
                      />
                      高级设置 · 各协议 Base URL
                    </button>
                    <div
                      v-show="providerAdvancedOpen"
                      class="mt-2 grid grid-cols-[minmax(56px,auto)_minmax(0,1fr)] items-center gap-x-4 gap-y-2"
                      data-testid="provider-advanced-body"
                    >
                      <label
                        v-for="protocol in providerEnabledProtocols"
                        :key="protocol"
                        class="contents"
                      >
                        <span class="truncate font-mono text-[10px] leading-tight text-stone-400" :title="protocol">{{ protocolBadgeLabel(protocol) }}</span>
                        <Input
                          :model-value="providerForm.endpoints[protocol].baseUrl"
                          :placeholder="defaultBaseUrlFor(protocol)"
                          :data-testid="`provider-baseurl-${protocol}`"
                          @update:model-value="providerForm.endpoints[protocol].baseUrl = $event"
                        />
                      </label>
                    </div>
                  </div>
                </div>
              </template>

              <template v-else-if="detailProvider">
                <!-- 迭代四：字段名与值同行、按长度两栏排布、行距减半。 -->
                <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                  <div class="text-sm font-medium text-stone-900">基础信息</div>
                  <dl class="mt-1.5 grid gap-x-4 gap-y-1 text-[13px] leading-5 sm:grid-cols-2">
                    <div class="flex min-w-0 items-baseline gap-2">
                      <dt class="shrink-0 text-[11px] uppercase tracking-[0.16em] text-stone-400">名称</dt>
                      <dd class="min-w-0 truncate text-stone-900">{{ detailProvider.name || "未命名提供商" }}</dd>
                    </div>
                    <div class="flex min-w-0 items-baseline gap-2">
                      <dt class="shrink-0 text-[11px] uppercase tracking-[0.16em] text-stone-400">已启用协议</dt>
                      <dd class="min-w-0 truncate text-stone-900">{{ detailProvider.supportedProtocols.join(" / ") }}</dd>
                    </div>
                  </dl>
                </section>

                <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                  <div class="text-sm font-medium text-stone-900">协议</div>
                  <div class="mt-1.5 space-y-1">
                    <div
                      v-for="endpoint in detailProvider.endpoints.filter((item) => item.enabled)"
                      :key="endpoint.protocol"
                      class="flex min-w-0 items-baseline justify-between gap-3 rounded-[0.35rem] bg-stone-100/75 px-2.5 py-1.5"
                    >
                      <span class="shrink-0 font-mono text-[11px] text-stone-900" :title="endpoint.protocol">{{ endpoint.protocol }}</span>
                      <span class="min-w-0 truncate text-[12px] text-stone-500">{{ endpoint.baseUrl }}</span>
                    </div>
                  </div>
                </section>
              </template>
                    </div>
                  </div>
                </div>
              </div>
            </section>

            <!-- ─── 一级折叠区 2/2：模型列表（create-provider 模式下隐藏，ADR 0013） ─── -->
            <section
              v-if="!isCreateMode || !isProviderEntity"
              class="rounded-[0.55rem] bg-white/72 px-3.5 py-2"
              data-testid="model-list-section"
            >
              <div
                class="group -mx-1 flex min-h-[1.75rem] cursor-pointer items-center justify-between gap-2 rounded-[0.35rem] px-1"
                :title="isEditingModel || modelCreateOpen ? '收起将放弃未保存的修改' : undefined"
                data-testid="model-list-header"
                @click="toggleModelSection()"
              >
                <button
                  type="button"
                  class="flex min-w-0 cursor-pointer flex-1 items-center gap-1 bg-transparent text-left outline-none"
                  :aria-expanded="modelSectionOpen"
                  aria-controls="model-list-body"
                  :aria-label="modelSectionOpen ? '收起模型列表' : '展开模型列表'"
                  data-testid="model-list-toggle"
                >
                  <ChevronDown
                    class="h-3.5 w-3.5 shrink-0 text-stone-400 transition-transform duration-200 motion-reduce:transition-none"
                    :class="modelSectionOpen ? 'rotate-180' : ''"
                  />
                  <span class="truncate text-sm font-semibold text-stone-950">模型列表</span>
                </button>

                <button
                  type="button"
                  class="shrink-0 cursor-pointer rounded-full px-2 py-0.5 text-[11px] font-medium transition"
                  :class="
                    smartRouteOverviewOpen
                      ? 'bg-stone-900 text-stone-50'
                      : 'bg-stone-100 text-stone-600 hover:bg-stone-200/80'
                  "
                  :aria-pressed="smartRouteOverviewOpen"
                  data-testid="smart-route-overview-toggle"
                  @click.stop="smartRouteOverviewOpen = !smartRouteOverviewOpen"
                >
                  智选总览 ({{ smartRouteEntries.length }})
                </button>

                <div v-if="modelActionsIdle" :class="HOVER_ACTIONS_CLASS" @click.stop>
                  <Tooltip v-if="detailProvider" text="添加模型" side="top">
                    <button
                      type="button"
                      :class="ICON_ACTION_CLASS"
                      aria-label="添加模型"
                      data-testid="model-create-open"
                      @click="openCatalogModal(detailProvider.id)"
                    >
                      <Plus class="h-3.5 w-3.5" />
                    </button>
                  </Tooltip>
                </div>
              </div>

                <div
                  v-if="smartRouteOverviewOpen"
                  class="mt-2 mb-1 space-y-1.5 rounded-[0.45rem] border border-amber-200/70 bg-amber-50/40 p-2.5"
                  data-testid="smart-route-overview-panel"
                >
                  <div class="flex items-center justify-between text-[11px] font-medium text-stone-700">
                    <span>跨提供商智选（Smart Route）阵容</span>
                    <span class="text-stone-400">按 旗舰 → 主力 排序</span>
                  </div>
                  <p v-if="smartRouteEntries.length === 0" class="py-1 text-[11px] text-stone-500">
                    尚未加入任何智选模型；点击任意模型行右侧的「智选」按钮即可纳入。
                  </p>
                  <div
                    v-for="entry in smartRouteEntries"
                    :key="`${entry.providerId}/${entry.model.id}`"
                    class="flex items-center justify-between gap-2 rounded-[0.35rem] bg-white/85 px-2.5 py-1.5"
                  >
                    <div class="min-w-0 flex-1">
                      <div class="flex items-center gap-1.5 text-[12px] font-medium text-stone-800">
                        <span class="truncate">{{ entry.model.name || entry.model.model }}</span>
                        <span class="shrink-0 rounded bg-stone-200/80 px-1.5 py-0.5 text-[10px] text-stone-700">{{ entry.tierLabel }}</span>
                        <span class="shrink-0 rounded bg-stone-100 px-1.5 py-0.5 text-[10px] text-stone-500">{{ entry.providerName }}</span>
                      </div>
                      <p v-if="entry.model.note" class="mt-0.5 truncate text-[11px] text-stone-500">
                        {{ entry.model.note }}
                      </p>
                    </div>
                    <button
                      type="button"
                      class="shrink-0 cursor-pointer rounded px-2 py-0.5 text-[10px] font-medium text-stone-500 hover:bg-stone-200/70 hover:text-stone-900"
                      @click="toggleModelDelegationPool(entry.providerId, entry.model, entry.providerName)"
                    >
                      移出
                    </button>
                  </div>
                </div>

              <div
                id="model-list-body"
                class="grid overflow-hidden transition-[grid-template-rows] duration-300 ease-out motion-reduce:transition-none"
                :style="{ gridTemplateRows: modelSectionOpen ? '1fr' : '0fr' }"
                :aria-hidden="!modelSectionOpen"
                :data-open="modelSectionOpen ? 'true' : 'false'"
                data-testid="model-list-body"
              >
                <div class="min-h-0">
                  <div class="pt-2">
                <!-- 新增模型表单卡（编辑态复用同一份表单标记，仅渲染位置不同；两份需同步维护）。 -->
                <div
                  v-if="modelCreateOpen"
                  class="mb-3 rounded-[0.45rem] bg-stone-100/70 px-3.5 py-3"
                  data-testid="model-create-card"
                >
                  <div class="flex items-center justify-between gap-2 pb-1">
                    <div class="text-sm font-medium text-stone-900">新增模型</div>
                    <div class="flex gap-1.5">
                      <Button size="sm" variant="ghost" data-testid="model-create-cancel" @click="cancelEditing()">取消</Button>
                      <Button v-if="canSaveModel" size="sm" variant="secondary" data-testid="model-create-save" @click="saveModelForm()">
                        <Save class="mr-1 h-4 w-4" />
                        {{ saving ? "保存中..." : "保存" }}
                      </Button>
                    </div>
                  </div>

                  <div class="config-form space-y-2">
                    <div class="grid gap-3 xl:grid-cols-[minmax(0,1fr)_minmax(0,1fr)]">
                      <label class="flex items-center gap-2 text-[11px] text-stone-500"><span class="shrink-0">名称</span><Input :model-value="modelForm.name" placeholder="例如：Claude Sonnet 4" @update:model-value="modelForm.name = $event"  class="min-w-0 flex-1" /></label>

                      <!-- D6（迭代五）：模型 ID 选择器——刷新图标在选择器右端，info 图标在外侧；
                           成功自动展开目录下拉，失败经 info 图标 + tooltip 呈现。 -->
                      <div class="space-y-1 text-[11px] text-stone-500">
                        <div class="flex items-center gap-2">
                          <span class="shrink-0">模型 ID</span>
                          <div class="relative min-w-0 flex-1">
                            <Input
                              :model-value="modelForm.model"
                              placeholder="手动填入，或点刷新从目录选择"
                              class="pr-16"
                              data-testid="model-id-input"
                              @update:model-value="modelForm.model = $event"
                            />
                            <div class="absolute right-1.5 top-1/2 flex -translate-y-1/2 items-center gap-0.5">
                              <button
                                type="button"
                                class="inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-[0.35rem] text-stone-400 transition hover:bg-[#f7e3bf] hover:text-stone-900 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70 disabled:cursor-not-allowed disabled:text-stone-300"
                                :disabled="catalogLoading && catalogIds.length === 0"
                                aria-label="从 /models 刷新模型列表"
                                data-testid="model-catalog-fetch"
                                @click.stop="fetchModelCatalog()"
                              >
                                <RefreshCw class="h-3.5 w-3.5" :class="catalogLoading ? 'animate-spin' : ''" />
                              </button>
                              <button
                                v-if="catalogIds.length > 0"
                                type="button"
                                class="inline-flex h-7 w-5 cursor-pointer items-center justify-center rounded text-stone-400 transition hover:text-stone-900 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70"
                                :aria-expanded="catalogPanelOpen"
                                aria-label="展开或收起模型目录"
                                data-testid="model-catalog-toggle"
                                @click.stop="toggleCatalogPanel()"
                              >
                                <ChevronDown
                                  class="h-3.5 w-3.5 transition-transform duration-200 motion-reduce:transition-none"
                                  :class="catalogPanelOpen ? 'rotate-180' : ''"
                                />
                              </button>
                            </div>
                          </div>

                          <!-- info / 失败语义图标：选择器外侧 -->
                          <Tooltip
                            :text="
                              catalogError
                                ? catalogError
                                : '点击右端刷新按钮，从该协议的 /models 接口获取可选模型 ID；在下拉列表中勾选后可批量添加'
                            "
                            side="top"
                          >
                            <span
                              class="inline-flex shrink-0 cursor-help items-center justify-center"
                              :class="catalogError ? 'text-rose-500' : 'text-stone-400'"
                              :data-testid="catalogError ? 'model-catalog-info-error' : 'model-catalog-info'"
                            >
                              <AlertTriangle v-if="catalogError" class="h-4 w-4" />
                              <Info v-else class="h-4 w-4" />
                            </span>
                          </Tooltip>
                        </div>

                        <div v-if="selectedCatalogIds.length > 0" class="flex flex-wrap gap-1 pt-0.5">
                          <span
                            v-for="id in selectedCatalogIds"
                            :key="id"
                            class="inline-flex max-w-full items-center gap-1 rounded-full bg-stone-900/85 py-[2px] pl-2 pr-1 font-mono text-[10px] leading-[1.4] text-stone-50"
                            :data-testid="`model-catalog-chip-${id}`"
                          >
                            <span class="truncate">{{ id }}</span>
                            <button type="button" class="cursor-pointer rounded-full p-0.5 hover:bg-white/20" :aria-label="`移除 ${id}`" @click="toggleCatalogSelection(id)">
                              <X class="h-3 w-3" />
                            </button>
                          </span>
                        </div>

                        <div
                          v-if="catalogIds.length > 0 && catalogPanelOpen"
                          class="rounded-[0.35rem] bg-white p-2 ring-1 ring-stone-200/70"
                          data-testid="model-catalog-panel"
                        >
                          <div class="flex items-center gap-2 pb-1.5">
                            <Search class="h-3.5 w-3.5 shrink-0 text-stone-400" />
                            <input
                              :value="catalogSearch"
                              placeholder="搜索模型..."
                              class="h-7 w-full min-w-0 rounded-[0.3rem] bg-stone-100/80 px-2 text-[12px] text-stone-900 outline-none transition focus:bg-white"
                              data-testid="model-catalog-search"
                              @input="catalogSearch = ($event.target as HTMLInputElement).value"
                            />
                            <span class="shrink-0 text-[10px] text-stone-400">{{ selectedCatalogIds.length }}/{{ catalogIds.length }}</span>
                          </div>
                          <div class="max-h-40 space-y-0.5 overflow-y-auto">
                            <label
                              v-for="id in filteredCatalogIds"
                              :key="id"
                              class="flex cursor-pointer items-center gap-2 rounded px-1.5 py-1 font-mono text-[11px] text-stone-800 transition hover:bg-[#f7e3bf]/60"
                            >
                              <input
                                type="checkbox"
                                class="accent-stone-900"
                                :checked="selectedCatalogIds.includes(id)"
                                :data-testid="`model-catalog-option-${id}`"
                                @change="toggleCatalogSelection(id)"
                              />
                              <span class="truncate">{{ id }}</span>
                            </label>
                          </div>
                          <Button
                            v-if="canAddSelectedCatalogModels"
                            size="sm"
                            variant="secondary"
                            class="mt-1.5 w-full justify-center"
                            data-testid="model-catalog-add-selected"
                            @click="addSelectedCatalogModels()"
                          >
                            <Plus class="mr-1 h-3.5 w-3.5" />
                            添加选中的 {{ selectedCatalogIds.length }} 个模型
                          </Button>
                        </div>
                      </div>
                    </div>

                    <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                      <div class="flex items-center gap-2 text-sm font-medium text-stone-900">
                        模型等级
                        <InfoTip text="用于 Lead 智选（Smart Route）按算力定位分流：主力（workhorse，默认执行/编码/测试与并行队友）、旗舰（flagship，稀缺配额，仅限顶层规划/深度评审/疑难升级）。" />
                      </div>
                      <div class="mt-2 flex flex-wrap gap-1.5" role="radiogroup" aria-label="模型等级">
                        <Tooltip
                          v-for="option in MODEL_TIER_OPTIONS"
                          :key="option.label"
                          :text="option.hint"
                          side="top"
                        >
                          <button
                            type="button"
                            role="radio"
                            :aria-checked="modelForm.tier === option.value"
                            class="cursor-pointer rounded-[0.45rem] px-2.5 py-1 text-[11px] font-medium transition"
                            :class="
                              modelForm.tier === option.value
                                ? 'bg-stone-900 text-stone-50'
                                : 'bg-stone-100/90 text-stone-600 hover:bg-stone-200/80'
                            "
                            @click="modelForm.tier = option.value"
                          >
                            {{ option.label }}
                          </button>
                        </Tooltip>
                      </div>
                      <label class="mt-2.5 block space-y-1 text-[11px] text-stone-500">
                        <span class="flex items-center justify-between">
                          <span>简短备注（注入智选上下文，说明该模型擅长什么）</span>
                          <span class="font-mono text-[10px]" :class="Array.from(modelForm.note).length > MODEL_NOTE_MAX_CHARS ? 'text-rose-600 font-medium' : 'text-stone-400'">{{ Array.from(modelForm.note).length }}/{{ MODEL_NOTE_MAX_CHARS }}</span>
                        </span>
                        <Input
                          :model-value="modelForm.note"
                          placeholder="例如：前端与样式强，响应快；复杂后端架构一般"
                          data-testid="model-note-input-create"
                          @update:model-value="modelForm.note = $event"
                        />
                      </label>
                    </section>

                    <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                      <div class="flex items-center gap-2 text-sm font-medium text-stone-900">
                        模型能力
                        <InfoTip text="能力保持输入 / 输出两行；图标悬停可查看说明，明暗表示启用与未启用。" />
                      </div>
                      <div class="mt-1.5 grid gap-x-4 gap-y-1 sm:grid-cols-2">
                        <div>
                          <div class="mb-1 text-[11px] uppercase tracking-[0.16em] text-stone-400">输入</div>
                          <div class="flex flex-wrap gap-2">
                            <Tooltip
                              v-for="option in inputCapabilityOptions"
                              :key="option.key"
                              :text="option.label"
                              side="top"
                            >
                              <button
                                type="button"
                                class="inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-[0.55rem] transition"
                                :class="
                                  modelForm[option.key]
                                    ? 'bg-stone-900 text-stone-50'
                                    : 'bg-stone-100/90 text-stone-500 hover:bg-stone-200/80'
                                "
                                :aria-label="option.label"
                                :aria-pressed="modelForm[option.key]"
                                @click="toggleCapability(option.key)"
                              >
                                <component :is="option.icon" class="h-4 w-4" />
                              </button>
                            </Tooltip>
                          </div>
                        </div>

                        <div>
                          <div class="mb-1 text-[11px] uppercase tracking-[0.16em] text-stone-400">输出</div>
                          <div class="flex flex-wrap gap-2">
                            <Tooltip
                              v-for="option in outputCapabilityOptions"
                              :key="option.key"
                              :text="option.label"
                              side="top"
                            >
                              <button
                                type="button"
                                class="inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-[0.55rem] transition"
                                :class="
                                  modelForm[option.key]
                                    ? 'bg-stone-900 text-stone-50'
                                    : 'bg-stone-100/90 text-stone-500 hover:bg-stone-200/80'
                                "
                                :aria-label="option.label"
                                :aria-pressed="modelForm[option.key]"
                                @click="toggleCapability(option.key)"
                              >
                                <component :is="option.icon" class="h-4 w-4" />
                              </button>
                            </Tooltip>
                          </div>
                        </div>
                      </div>
                    </section>

                    <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                      <div class="flex items-center gap-2 text-sm font-medium text-stone-900">
                        模型参数
                        <InfoTip text="上下文与最大输出以 K/M 显示；徽标为常规项，点选即填入。" />
                      </div>
                      <div class="mt-3 grid gap-3 xl:grid-cols-2">
                        <div class="space-y-1 text-[11px] text-stone-500">
                          <div class="flex items-center gap-2"><span class="shrink-0">上下文长度</span><Input :model-value="modelForm.contextWindowTokens" type="number" @update:model-value="modelForm.contextWindowTokens = $event"  class="min-w-0 flex-1" /></div>
                          <div class="flex flex-wrap gap-1 pt-0.5">
                            <button
                              v-for="preset in CONTEXT_TOKEN_PRESETS"
                              :key="preset"
                              type="button"
                              class="rounded-full bg-white/80 px-2 py-[2px] text-[10px] leading-[1.4] text-stone-500 ring-1 ring-stone-200/70 transition hover:bg-[#f7e3bf] hover:text-stone-900"
                              :data-testid="`context-preset-${formatTokenUnit(preset, '')}`"
                              @click="modelForm.contextWindowTokens = String(preset)"
                            >
                              {{ formatTokenUnit(preset, "") }}
                            </button>
                          </div>
                        </div>
                        <div class="space-y-1 text-[11px] text-stone-500">
                          <div class="flex items-center gap-2"><span class="shrink-0">最大输出长度</span><Input :model-value="modelForm.maxOutputTokens" type="number" @update:model-value="modelForm.maxOutputTokens = $event"  class="min-w-0 flex-1" /></div>
                          <div class="flex flex-wrap gap-1 pt-0.5">
                            <button
                              v-for="preset in MAX_OUTPUT_TOKEN_PRESETS"
                              :key="preset"
                              type="button"
                              class="rounded-full bg-white/80 px-2 py-[2px] text-[10px] leading-[1.4] text-stone-500 ring-1 ring-stone-200/70 transition hover:bg-[#f7e3bf] hover:text-stone-900"
                              :data-testid="`output-preset-${formatTokenUnit(preset, '')}`"
                              @click="modelForm.maxOutputTokens = String(preset)"
                            >
                              {{ formatTokenUnit(preset, "") }}
                            </button>
                          </div>
                        </div>
                      </div>
                    </section>
                    <!-- D6：高级设置——协议（默认 openai-completions）与 Base URL 覆盖。 -->
                    <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                      <button
                        type="button"
                        class="inline-flex cursor-pointer items-center gap-1 text-[13px] font-medium text-stone-900 transition hover:text-stone-700 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70"
                        data-testid="model-advanced-toggle-create"
                        :aria-expanded="modelAdvancedOpen"
                        @click="modelAdvancedOpen = !modelAdvancedOpen"
                      >
                        <ChevronDown
                          class="h-3.5 w-3.5 shrink-0 text-stone-400 transition-transform duration-200 motion-reduce:transition-none"
                          :class="modelAdvancedOpen ? 'rotate-180' : ''"
                        />
                        高级设置
                        <InfoTip text="模型可改用提供商已开启的其他协议，并可覆盖 Base URL；默认 openai-completions、继承提供商地址。" />
                      </button>
                      <div
                        v-show="modelAdvancedOpen"
                        class="mt-2 grid gap-2.5 xl:grid-cols-2"
                        data-testid="model-advanced-body-create"
                      >
                        <div class="space-y-1 text-[11px] text-stone-500">
                          <span>协议</span>
                          <div class="flex flex-wrap items-center gap-1.5 pt-0.5" role="radiogroup" aria-label="协议" data-testid="model-advanced-protocol-create">
                            <button
                              v-for="protocol in endpointOrder"
                              :key="protocol"
                              type="button"
                              class="cursor-pointer rounded-full px-2.5 py-1 font-mono text-[11px] leading-[1.4] transition"
                              :class="
                                modelForm.protocol === protocol
                                  ? 'bg-stone-900 text-white'
                                  : 'bg-white/85 text-stone-500 ring-1 ring-stone-200/80 hover:bg-[#f7e3bf] hover:text-stone-900'
                              "
                              :aria-checked="modelForm.protocol === protocol"
                              :data-testid="`model-advanced-protocol-option-create-${protocol}`"
                              @click="modelForm.protocol = protocol"
                            >
                              {{ protocol }}
                            </button>
                          </div>
                        </div>
                        <label class="space-y-1 text-[11px] text-stone-500">
                          <span>Base URL 覆盖</span>
                          <Input
                            :model-value="modelForm.baseUrlOverride"
                            :placeholder="resolvedModelBaseUrl"
                            data-testid="model-advanced-baseurl-create"
                            @update:model-value="modelForm.baseUrlOverride = $event"
                          />
                        </label>
                      </div>
                    </section>
                  </div>
                </div>

                <p
                  v-if="detailProvider && detailProvider.models.length === 0 && !modelCreateOpen"
                  class="py-2 text-[12px] leading-5 text-stone-500"
                  data-testid="model-list-empty"
                >
                  该提供商暂无模型；点击右上角"新增模型"开始接入。
                </p>

                <div class="space-y-1.5">
                  <div
                    v-for="model in detailProvider?.models ?? []"
                    :key="model.id"
                    class="overflow-hidden rounded-[0.45rem] bg-stone-100/50"
                  >
                    <!-- D8/D9：整行为折叠 trigger（编辑中收起即取消）；行容器 group，
                         行尾 编辑/删除 悬停显隐，chevron 恒显为纯指示器。 -->
                    <div
                      class="group flex cursor-pointer items-center justify-between gap-2 rounded-[0.35rem] px-2 py-1.5 transition-colors hover:bg-white/74 motion-reduce:transition-none"
                      :data-testid="`model-list-item-${model.id}`"
                      @click="toggleModelRow(detailProvider!.id, model.id)"
                    >
                      <button
                        type="button"
                        class="flex min-w-0 cursor-pointer flex-1 items-center rounded-[0.35rem] px-1 py-0.5 text-left outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70"
                        :aria-expanded="expandedModelId === model.id"
                        :aria-controls="`model-detail-${model.id}`"
                      >
                        <span class="min-w-0">
                          <span class="flex items-center gap-1.5 truncate text-[12px] font-medium text-stone-800">
                            <span class="truncate">{{ model.name || "未命名模型" }}</span>
                            <span
                              v-if="effectiveModelTierLabel(model)"
                              class="shrink-0 rounded px-1.5 py-0.5 text-[10px] font-medium"
                              :class="model.tier ? 'bg-stone-200/80 text-stone-700' : 'bg-stone-100 text-stone-500'"
                            >
                              {{ effectiveModelTierLabel(model) }}
                            </span>
                          </span>
                          <span class="mt-0.5 block truncate font-mono text-[11px] text-stone-500">
                            {{ model.protocol || detailProvider?.protocol }} · {{ model.model || "未填写模型 ID" }}<template v-if="model.note"> · {{ model.note }}</template>
                          </span>
                        </span>
                      </button>

                      <Tooltip
                        v-if="detailProvider"
                        :text="
                          isModelInDelegationPool(detailProvider.id, model, detailProvider.name)
                            ? '已在智选池中（点击移出）'
                            : '点击加入智选（Smart Route）'
                        "
                        side="top"
                      >
                        <button
                          type="button"
                          class="shrink-0 cursor-pointer rounded-[0.4rem] px-2 py-0.5 text-[10px] font-medium transition"
                          :class="
                            isModelInDelegationPool(detailProvider.id, model, detailProvider.name)
                              ? 'bg-stone-900 text-stone-50'
                              : 'bg-stone-200/70 text-stone-500 hover:bg-stone-300/70 hover:text-stone-700'
                          "
                          :aria-pressed="isModelInDelegationPool(detailProvider.id, model, detailProvider.name)"
                          :data-testid="`model-row-pool-${model.id}`"
                          @click.stop="toggleModelDelegationPool(detailProvider!.id, model, detailProvider!.name)"
                        >
                          智选
                        </button>
                      </Tooltip>

                      <div :class="HOVER_ACTIONS_CLASS" @click.stop>
                        <Tooltip v-if="modelActionsIdle" text="编辑" side="top">
                          <button
                            type="button"
                            :class="ICON_ACTION_CLASS"
                            aria-label="编辑模型"
                            :data-testid="`model-row-edit-${model.id}`"
                            @click="beginEditModel(detailProvider!.id, model.id)"
                          >
                            <Pencil class="h-3.5 w-3.5" />
                          </button>
                        </Tooltip>
                        <Tooltip v-if="modelActionsIdle" text="删除" side="top">
                          <ConfirmPopover
                            :title="`删除模型「${model.name || model.model || '未命名模型'}」？`"
                            description="此操作不可撤销。"
                            side="bottom"
                            align="end"
                            @confirm="removeModelById(detailProvider!.id, model.id)"
                          >
                            <button
                              type="button"
                              :class="ICON_ACTION_CLASS"
                              aria-label="删除模型"
                              :data-testid="`model-row-delete-${model.id}`"
                            >
                              <Trash2 class="h-3.5 w-3.5" />
                            </button>
                          </ConfirmPopover>
                        </Tooltip>
                        <ChevronDown
                          aria-hidden="true"
                          class="h-3.5 w-3.5 shrink-0 text-stone-400 transition-transform duration-200 motion-reduce:transition-none"
                          :class="expandedModelId === model.id ? 'rotate-180' : ''"
                        />
                      </div>
                    </div>

                    <div
                      :id="`model-detail-${model.id}`"
                      class="grid overflow-hidden transition-[grid-template-rows] duration-300 ease-out motion-reduce:transition-none"
                      :style="{ gridTemplateRows: expandedModelId === model.id ? '1fr' : '0fr' }"
                      :aria-hidden="expandedModelId !== model.id"
                      :data-open="expandedModelId === model.id ? 'true' : 'false'"
                      :data-testid="`model-detail-${model.id}`"
                    >
                      <div class="min-h-0">
                        <div
                          class="px-3 pb-3 pt-3"
                          :class="expandedModelId === model.id ? 'border-t border-stone-200/60' : ''"
                        >
                      <div
                        v-if="isEditingModel && editorState.modelId === model.id"
                        class="flex justify-end gap-1.5 pb-2"
                      >
                        <Button
                          size="sm"
                          variant="ghost"
                          :data-testid="`model-edit-cancel-${model.id}`"
                          @click="cancelEditing()"
                        >取消</Button>
                        <Button
                          v-if="canSaveModel"
                          size="sm"
                          variant="secondary"
                          :data-testid="`model-edit-save-${model.id}`"
                          @click="saveModelForm()"
                        >
                          <Check v-if="modelSaveSucceeded && !saving" class="mr-1 h-4 w-4" />
                          <Save v-else class="mr-1 h-4 w-4" />
                          {{ saving ? "保存中..." : modelSaveSucceeded ? "已保存" : "保存" }}
                        </Button>
                      </div>

                      <div class="config-form space-y-2">
                        <template v-if="isEditingModel && editorState.modelId === model.id">
                <div class="grid gap-3 xl:grid-cols-[minmax(0,1fr)_minmax(0,1fr)]">
                  <label class="flex items-center gap-2 text-[11px] text-stone-500"><span class="shrink-0">名称</span><Input :model-value="modelForm.name" placeholder="例如：Claude Sonnet 4" @update:model-value="modelForm.name = $event"  class="min-w-0 flex-1" /></label>

                  <!-- D6（迭代五）：编辑态同款选择器——刷新图标在输入框右端、info 在外侧；
                       目录下拉单击即填充（单选，无批量）。 -->
                  <div class="space-y-1 text-[11px] text-stone-500">
                    <div class="flex items-center gap-2">
                      <span class="shrink-0">模型 ID</span>
                      <div class="relative min-w-0 flex-1">
                        <Input
                          :model-value="modelForm.model"
                          placeholder="例如：claude-sonnet-4-20250514"
                          class="pr-16"
                          @update:model-value="modelForm.model = $event"
                        />
                        <div class="absolute right-1.5 top-1/2 flex -translate-y-1/2 items-center gap-0.5">
                          <button
                            type="button"
                            class="inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-[0.35rem] text-stone-400 transition hover:bg-[#f7e3bf] hover:text-stone-900 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70 disabled:cursor-not-allowed disabled:text-stone-300"
                            :disabled="catalogLoading && catalogIds.length === 0"
                            aria-label="从 /models 刷新模型列表"
                            data-testid="model-catalog-fetch-edit"
                            @click.stop="fetchModelCatalog()"
                          >
                            <RefreshCw class="h-3.5 w-3.5" :class="catalogLoading ? 'animate-spin' : ''" />
                          </button>
                          <button
                            v-if="catalogIds.length > 0"
                            type="button"
                            class="inline-flex h-7 w-5 cursor-pointer items-center justify-center rounded text-stone-400 transition hover:text-stone-900 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70"
                            :aria-expanded="catalogPanelOpen"
                            aria-label="展开或收起模型目录"
                            data-testid="model-catalog-toggle-edit"
                            @click.stop="toggleCatalogPanel()"
                          >
                            <ChevronDown
                              class="h-3.5 w-3.5 transition-transform duration-200 motion-reduce:transition-none"
                              :class="catalogPanelOpen ? 'rotate-180' : ''"
                            />
                          </button>
                        </div>
                      </div>

                      <Tooltip
                        :text="
                          catalogError
                            ? catalogError
                            : '点击右端刷新按钮，从该协议的 /models 接口获取可选模型 ID；在下拉列表中勾选后可批量添加'
                        "
                        side="top"
                      >
                        <span
                          class="inline-flex shrink-0 cursor-help items-center justify-center"
                          :class="catalogError ? 'text-rose-500' : 'text-stone-400'"
                          :data-testid="catalogError ? 'model-catalog-info-error-edit' : 'model-catalog-info-edit'"
                        >
                          <AlertTriangle v-if="catalogError" class="h-4 w-4" />
                          <Info v-else class="h-4 w-4" />
                        </span>
                      </Tooltip>
                    </div>

                    <div v-if="selectedCatalogIds.length > 0" class="flex flex-wrap gap-1 pt-0.5">
                      <span
                        v-for="id in selectedCatalogIds"
                        :key="id"
                        class="inline-flex max-w-full items-center gap-1 rounded-full bg-stone-900/85 py-[2px] pl-2 pr-1 font-mono text-[10px] leading-[1.4] text-stone-50"
                        :data-testid="`model-catalog-chip-edit-${id}`"
                      >
                        <span class="truncate">{{ id }}</span>
                        <button type="button" class="cursor-pointer rounded-full p-0.5 hover:bg-white/20" :aria-label="`移除 ${id}`" @click="toggleCatalogSelection(id)">
                          <X class="h-3 w-3" />
                        </button>
                      </span>
                    </div>

                    <div
                      v-if="catalogIds.length > 0 && catalogPanelOpen"
                      class="rounded-[0.35rem] bg-white p-2 ring-1 ring-stone-200/70"
                      data-testid="model-catalog-panel-edit"
                    >
                      <div class="flex items-center gap-2 pb-1.5">
                        <Search class="h-3.5 w-3.5 shrink-0 text-stone-400" />
                        <input
                          :value="catalogSearch"
                          placeholder="搜索模型..."
                          class="h-7 w-full min-w-0 rounded-[0.3rem] bg-stone-100/80 px-2 text-[12px] text-stone-900 outline-none transition focus:bg-white"
                          data-testid="model-catalog-search-edit"
                          @input="catalogSearch = ($event.target as HTMLInputElement).value"
                        />
                        <span class="shrink-0 text-[10px] text-stone-400">{{ selectedCatalogIds.length }}/{{ catalogIds.length }}</span>
                      </div>
                      <div class="max-h-40 space-y-0.5 overflow-y-auto">
                        <label
                          v-for="id in filteredCatalogIds"
                          :key="id"
                          class="flex cursor-pointer items-center gap-2 rounded px-1.5 py-1 font-mono text-[11px] text-stone-800 transition hover:bg-[#f7e3bf]/60"
                        >
                          <input
                            type="checkbox"
                            class="accent-stone-900"
                            :checked="selectedCatalogIds.includes(id)"
                            :data-testid="`model-catalog-option-edit-${id}`"
                            @change="toggleCatalogSelection(id)"
                          />
                          <span class="truncate">{{ id }}</span>
                        </label>
                      </div>
                      <Button
                        v-if="selectedCatalogIds.length > 0 && !catalogLoading"
                        size="sm"
                        variant="secondary"
                        class="mt-1.5 w-full justify-center"
                        data-testid="model-catalog-add-selected-edit"
                        @click="addSelectedCatalogModels()"
                      >
                        <Plus class="mr-1 h-3.5 w-3.5" />
                        添加选中的 {{ selectedCatalogIds.length }} 个模型
                      </Button>
                    </div>
                  </div>
                </div>

                <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                  <div class="flex items-center gap-2 text-sm font-medium text-stone-900">
                    模型等级
                    <InfoTip text="用于 Lead 智选（Smart Route）按算力定位分流：主力（workhorse，默认执行/编码/测试与并行队友）、旗舰（flagship，稀缺配额，仅限顶层规划/深度评审/疑难升级）。" />
                  </div>
                  <div class="mt-2 flex flex-wrap gap-1.5" role="radiogroup" aria-label="模型等级">
                    <Tooltip
                      v-for="option in MODEL_TIER_OPTIONS"
                      :key="option.label"
                      :text="option.hint"
                      side="top"
                    >
                      <button
                        type="button"
                        role="radio"
                        :aria-checked="modelForm.tier === option.value"
                        class="cursor-pointer rounded-[0.45rem] px-2.5 py-1 text-[11px] font-medium transition"
                        :class="
                          modelForm.tier === option.value
                            ? 'bg-stone-900 text-stone-50'
                            : 'bg-stone-100/90 text-stone-600 hover:bg-stone-200/80'
                        "
                        @click="modelForm.tier = option.value"
                      >
                        {{ option.label }}
                      </button>
                    </Tooltip>
                  </div>
                  <label class="mt-2.5 block space-y-1 text-[11px] text-stone-500">
                    <span class="flex items-center justify-between">
                      <span>简短备注（注入智选上下文）</span>
                      <span class="font-mono text-[10px]" :class="Array.from(modelForm.note).length > MODEL_NOTE_MAX_CHARS ? 'text-rose-600 font-medium' : 'text-stone-400'">{{ Array.from(modelForm.note).length }}/{{ MODEL_NOTE_MAX_CHARS }}</span>
                    </span>
                    <Input
                      :model-value="modelForm.note"
                      placeholder="例如：前端与样式强，响应快；复杂后端架构一般"
                      data-testid="model-note-input-edit"
                      @update:model-value="modelForm.note = $event"
                    />
                  </label>
                </section>

                <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                  <div class="flex items-center gap-2 text-sm font-medium text-stone-900">
                    模型能力
                    <InfoTip text="能力保持输入 / 输出两行；图标悬停可查看说明，明暗表示启用与未启用。" />
                  </div>
                  <div class="mt-1.5 grid gap-x-4 gap-y-1 sm:grid-cols-2">
                    <div>
                      <div class="mb-1 text-[11px] uppercase tracking-[0.16em] text-stone-400">输入</div>
                      <div class="flex flex-wrap gap-2">
                        <Tooltip
                          v-for="option in inputCapabilityOptions"
                          :key="option.key"
                          :text="option.label"
                          side="top"
                        >
                          <button
                            type="button"
                            class="inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-[0.55rem] transition"
                            :class="
                              modelForm[option.key]
                                ? 'bg-stone-900 text-stone-50'
                                : 'bg-stone-100/90 text-stone-500 hover:bg-stone-200/80'
                            "
                            :aria-label="option.label"
                            :aria-pressed="modelForm[option.key]"
                            @click="toggleCapability(option.key)"
                          >
                            <component :is="option.icon" class="h-4 w-4" />
                          </button>
                        </Tooltip>
                      </div>
                    </div>

                    <div>
                      <div class="mb-1 text-[11px] uppercase tracking-[0.16em] text-stone-400">输出</div>
                      <div class="flex flex-wrap gap-2">
                        <Tooltip
                          v-for="option in outputCapabilityOptions"
                          :key="option.key"
                          :text="option.label"
                          side="top"
                        >
                          <button
                            type="button"
                            class="inline-flex h-7 w-7 cursor-pointer items-center justify-center rounded-[0.55rem] transition"
                            :class="
                              modelForm[option.key]
                                ? 'bg-stone-900 text-stone-50'
                                : 'bg-stone-100/90 text-stone-500 hover:bg-stone-200/80'
                            "
                            :aria-label="option.label"
                            :aria-pressed="modelForm[option.key]"
                            @click="toggleCapability(option.key)"
                          >
                            <component :is="option.icon" class="h-4 w-4" />
                          </button>
                        </Tooltip>
                      </div>
                    </div>
                  </div>
                </section>

                <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                  <div class="flex items-center gap-2 text-sm font-medium text-stone-900">
                    模型参数
                    <InfoTip text="上下文与最大输出以 K/M 显示；徽标为常规项，点选即填入。" />
                  </div>
                  <div class="mt-3 grid gap-3 xl:grid-cols-2">
                    <div class="space-y-1 text-[11px] text-stone-500">
                      <div class="flex items-center gap-2"><span class="shrink-0">上下文长度</span><Input :model-value="modelForm.contextWindowTokens" type="number" @update:model-value="modelForm.contextWindowTokens = $event"  class="min-w-0 flex-1" /></div>
                      <div class="flex flex-wrap gap-1 pt-0.5">
                        <button
                          v-for="preset in CONTEXT_TOKEN_PRESETS"
                          :key="preset"
                          type="button"
                          class="rounded-full bg-white/80 px-2 py-[2px] text-[10px] leading-[1.4] text-stone-500 ring-1 ring-stone-200/70 transition hover:bg-[#f7e3bf] hover:text-stone-900"
                          :data-testid="`context-preset-${formatTokenUnit(preset, '')}`"
                          @click="modelForm.contextWindowTokens = String(preset)"
                        >
                          {{ formatTokenUnit(preset, "") }}
                        </button>
                      </div>
                    </div>
                    <div class="space-y-1 text-[11px] text-stone-500">
                      <div class="flex items-center gap-2"><span class="shrink-0">最大输出长度</span><Input :model-value="modelForm.maxOutputTokens" type="number" @update:model-value="modelForm.maxOutputTokens = $event"  class="min-w-0 flex-1" /></div>
                      <div class="flex flex-wrap gap-1 pt-0.5">
                        <button
                          v-for="preset in MAX_OUTPUT_TOKEN_PRESETS"
                          :key="preset"
                          type="button"
                          class="rounded-full bg-white/80 px-2 py-[2px] text-[10px] leading-[1.4] text-stone-500 ring-1 ring-stone-200/70 transition hover:bg-[#f7e3bf] hover:text-stone-900"
                          :data-testid="`output-preset-${formatTokenUnit(preset, '')}`"
                          @click="modelForm.maxOutputTokens = String(preset)"
                        >
                          {{ formatTokenUnit(preset, "") }}
                        </button>
                      </div>
                    </div>
                  </div>
                </section>

                <!-- D6：高级设置——编辑态同款（协议/Base URL 覆盖），与创建卡同步维护。 -->
                <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                  <button
                    type="button"
                    class="inline-flex cursor-pointer items-center gap-1 text-[13px] font-medium text-stone-900 transition hover:text-stone-700 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70"
                    data-testid="model-advanced-toggle-edit"
                    :aria-expanded="modelAdvancedOpen"
                    @click="modelAdvancedOpen = !modelAdvancedOpen"
                  >
                    <ChevronDown
                      class="h-3.5 w-3.5 shrink-0 text-stone-400 transition-transform duration-200 motion-reduce:transition-none"
                      :class="modelAdvancedOpen ? 'rotate-180' : ''"
                    />
                    高级设置
                    <InfoTip text="模型可改用提供商已开启的其他协议，并可覆盖 Base URL。" />
                  </button>
                  <div
                    v-show="modelAdvancedOpen"
                    class="mt-2 grid gap-2.5 xl:grid-cols-2"
                    data-testid="model-advanced-body-edit"
                  >
                    <div class="space-y-1 text-[11px] text-stone-500">
                      <span>协议</span>
                      <div class="flex flex-wrap items-center gap-1.5 pt-0.5" role="radiogroup" aria-label="协议" data-testid="model-advanced-protocol-edit">
                        <button
                          v-for="protocol in endpointOrder"
                          :key="protocol"
                          type="button"
                          class="cursor-pointer rounded-full px-2.5 py-1 font-mono text-[11px] leading-[1.4] transition"
                          :class="
                            modelForm.protocol === protocol
                              ? 'bg-stone-900 text-white'
                              : 'bg-white/85 text-stone-500 ring-1 ring-stone-200/80 hover:bg-[#f7e3bf] hover:text-stone-900'
                          "
                          :aria-checked="modelForm.protocol === protocol"
                          :data-testid="`model-advanced-protocol-option-edit-${protocol}`"
                          @click="modelForm.protocol = protocol"
                        >
                          {{ protocol }}
                        </button>
                      </div>
                    </div>
                    <label class="space-y-1 text-[11px] text-stone-500">
                      <span>Base URL 覆盖</span>
                      <Input
                        :model-value="modelForm.baseUrlOverride"
                        :placeholder="resolvedModelBaseUrl"
                        data-testid="model-advanced-baseurl-edit"
                        @update:model-value="modelForm.baseUrlOverride = $event"
                      />
                    </label>
                  </div>
                </section>
              </template>

                        <template v-else-if="!isEditingModel && editorState.modelId === model.id && detailModel">
                <!-- 迭代四：字段名与值同行、两栏排布、行距减半。 -->
                <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                  <div class="text-sm font-medium text-stone-900">模型信息</div>
                  <dl class="mt-1.5 flex flex-wrap items-baseline gap-x-6 gap-y-1 text-[13px] leading-5">
                    <div class="flex min-w-0 items-baseline gap-2">
                      <dt class="shrink-0 text-[11px] uppercase tracking-[0.16em] text-stone-400">名称</dt>
                      <dd class="min-w-0 truncate text-stone-900">{{ detailModel.name || "未命名模型" }}</dd>
                    </div>
                    <div class="flex min-w-0 items-baseline gap-2">
                      <dt class="shrink-0 text-[11px] uppercase tracking-[0.16em] text-stone-400">模型 ID</dt>
                      <dd class="min-w-0 break-words font-mono text-[12px] text-stone-900">{{ detailModel.model || "未填写模型 ID" }}</dd>
                    </div>
                  </dl>
                </section>

                  <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                    <div class="text-sm font-medium text-stone-900">模型能力</div>
                    <div class="mt-1.5 grid gap-x-4 gap-y-1 sm:grid-cols-2">
                      <div>
                        <div class="mb-1 text-[11px] uppercase tracking-[0.16em] text-stone-400">输入</div>
                        <div class="flex flex-wrap gap-1.5">
                          <Tooltip
                            v-for="option in inputCapabilityOptions"
                            :key="option.key"
                            :text="option.label"
                            side="top"
                          >
                            <div
                              class="inline-flex h-7 w-7 cursor-default items-center justify-center rounded-[0.55rem]"
                              :class="
                                ({ ...createDefaultCapabilities(), ...detailModel.capabilities })[option.key]
                                  ? 'bg-stone-900 text-stone-50'
                                  : 'bg-stone-100/90 text-stone-500'
                              "
                            >
                              <component :is="option.icon" class="h-4 w-4" />
                            </div>
                          </Tooltip>
                        </div>
                      </div>

                      <div>
                        <div class="mb-1 text-[11px] uppercase tracking-[0.16em] text-stone-400">输出</div>
                        <div class="flex flex-wrap gap-1.5">
                          <Tooltip
                            v-for="option in outputCapabilityOptions"
                            :key="option.key"
                            :text="option.label"
                            side="top"
                          >
                            <div
                              class="inline-flex h-7 w-7 cursor-default items-center justify-center rounded-[0.55rem]"
                              :class="
                                ({ ...createDefaultCapabilities(), ...detailModel.capabilities })[option.key]
                                  ? 'bg-stone-900 text-stone-50'
                                  : 'bg-stone-100/90 text-stone-500'
                              "
                            >
                              <component :is="option.icon" class="h-4 w-4" />
                            </div>
                          </Tooltip>
                        </div>
                      </div>
                    </div>
                  </section>

                <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                  <div class="flex items-center justify-between gap-2 text-sm font-medium text-stone-900">
                    <span>模型等级</span>
                    <span class="rounded bg-stone-100 px-2 py-0.5 text-[11px] font-medium text-stone-700">
                      {{ effectiveModelTierLabel(detailModel) || formatModelTierLabel(detailModel.tier) }}
                    </span>
                  </div>
                  <p v-if="detailModel.note" class="mt-1.5 text-[12px] text-stone-600">
                    备注：{{ detailModel.note }}
                  </p>
                </section>

                <section class="rounded-[0.45rem] bg-white/72 px-3.5 py-2">
                  <div class="text-sm font-medium text-stone-900">模型参数</div>
                  <div class="mt-3 grid gap-3 xl:grid-cols-2">
                    <div>
                      <div class="text-[11px] uppercase tracking-[0.16em] text-stone-400">上下文长度</div>
                      <div class="mt-1 rounded-[0.45rem] bg-stone-100/75 px-3 py-2.5 text-[13px] text-stone-900">
                        {{ formatTokenUnit(detailModel.capabilities.contextWindowTokens, "1M") }}
                      </div>
                    </div>
                    <div>
                      <div class="text-[11px] uppercase tracking-[0.16em] text-stone-400">最大输出长度</div>
                      <div class="mt-1 rounded-[0.45rem] bg-stone-100/75 px-3 py-2.5 text-[13px] text-stone-900">
                        {{ formatTokenUnit(detailModel.maxOutputTokens, "64K") }}
                      </div>
                    </div>
                  </div>
                </section>
              </template>
                      </div>
                        </div>
                      </div>
                    </div>
                  </div>
                </div>
                  </div>
                </div>
              </div>
            </section>
          </div>
        </ScrollArea>
      </template>
    </section>

    <!-- 全局 Toast 提示（如提供商删除等瞬态反馈） -->
    <transition
      enter-active-class="transition duration-200 ease-out"
      enter-from-class="translate-y-2 opacity-0"
      enter-to-class="translate-y-0 opacity-100"
      leave-active-class="transition duration-150 ease-in"
      leave-from-class="translate-y-0 opacity-100"
      leave-to-class="translate-y-2 opacity-0"
    >
      <div
        v-if="toastMessage"
        class="fixed bottom-6 right-6 z-50 flex items-center gap-2 rounded-[0.45rem] bg-stone-900/90 px-3.5 py-2.5 text-xs text-white shadow-lg backdrop-blur"
        data-testid="provider-toast"
      >
        <span>{{ toastMessage }}</span>
      </div>
    </transition>


    <!-- 点击“添加模型”弹窗：获取并展示该 provider 下所有模型，支持多选批量添加 -->
    <ProviderCatalogModal
      v-model:open="catalogModalOpen"
      v-model:catalog-search="catalogSearch"
      :catalog-loading="catalogLoading"
      :catalog-error="catalogError"
      :catalog-ids="catalogIds"
      :filtered-catalog-ids="filteredCatalogIds"
      :selected-catalog-ids="selectedCatalogIds"
      :can-add-selected-catalog-models="canAddSelectedCatalogModels"
      :saving="saving"
      :provider-name="detailProvider?.name ?? ''"
      :icon-action-class="ICON_ACTION_CLASS"
      @manual-create="catalogModalOpen = false; detailProvider && beginCreateModel(detailProvider.id)"
      @refresh="fetchModelCatalog()"
      @toggle-select-all="toggleSelectAllCatalog()"
      @toggle-select="toggleCatalogSelection($event)"
      @add-selected="addSelectedCatalogModels()"
    />
  </section>
</template>

<style scoped>
.config-form :deep(input) {
  height: 2.5rem;
  border-radius: 0.45rem;
  border: none;
  background: rgb(255 255 255 / 0.82);
  padding-inline: 0.75rem;
  box-shadow: none;
}

/* D7：输入面统一与卡片底色区分的白底（含 select/textarea 与目录搜索框）。 */
.config-form :deep(input:focus-visible),
.model-catalog-search:focus,
.catalog-search-input:focus {
  background: rgb(255 255 255 / 0.98);
  outline: none;
}

.config-form :deep(select),
.config-form :deep(textarea) {
  border-radius: 0.45rem;
  border: none;
  background: rgb(255 255 255 / 0.82);
  padding-inline: 0.75rem;
  font-size: 0.875rem;
  color: rgb(28 25 23);
  outline: none;
  transition: background-color 160ms ease;
}

.config-form :deep(select:focus),
.config-form :deep(textarea:focus) {
  background: rgb(255 255 255 / 0.98);
}

.config-select {
  height: 2.5rem;
  width: 100%;
  border-radius: 0.45rem;
  border: none;
  background: rgb(255 255 255 / 0.82);
  padding-inline: 0.75rem;
  font-size: 0.875rem;
  color: rgb(28 25 23);
  outline: none;
  transition: background-color 160ms ease;
}

.config-select:focus {
  outline: none;
  background: rgb(255 255 255 / 0.98);
}
</style>

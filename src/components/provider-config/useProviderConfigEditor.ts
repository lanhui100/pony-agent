// 从 ProviderConfigPage.vue 拆出的编辑器状态与动作编排 composable
import { computed, onBeforeUnmount, reactive, ref, watch } from "vue";
import { storeToRefs } from "pinia";
import {
  Brain,
  Image as ImageIcon,
  Mic,
  Type,
  Video,
} from "lucide-vue-next";
import {
  buildProviderModelConfig,
  inferModelTier,
  MODEL_NOTE_MAX_CHARS,
  normalizeModelNote,
  createDefaultCapabilities,
  defaultBaseUrlFor,
  resolveCapabilityDeclaration,
  resolveModelUserPolicy,
  useProviderStore,
} from "@/stores/providers";
import type {
  ProviderAuthType,
  ProviderConfig,
  ProviderModelCapabilities,
  ProviderModelConfig,
  ProviderModelTier,
  ProviderProtocol,
  ProviderProtocolEndpoint,
} from "@/types/provider";


export function useProviderConfigEditor() {
  type ProviderEndpointFormState = {
    enabled: boolean;
    baseUrl: string;
    /** UI 不再暴露认证方式选择；保留既有值避免静默改写显式覆盖（如网关强制 Bearer）。 */
    authType: ProviderAuthType;
  };

  type ProviderFormState = {
    name: string;
    endpoints: Record<ProviderProtocol, ProviderEndpointFormState>;
    apiKeyValue: string;
  };

  type ModelFormState = {
    id: string | null;
    name: string;
    model: string;
    contextWindowTokens: string;
    maxOutputTokens: string;
    supportsReasoning: boolean;
    supportsImageInput: boolean;
    supportsVideoInput: boolean;
    supportsAudioInput: boolean;
    supportsTextOutput: boolean;
    supportsImageOutput: boolean;
    supportsVideoOutput: boolean;
    supportsAudioOutput: boolean;
    /** 高级设置：模型级协议（仅限提供商已启用集合），默认 openai-completions。 */
    protocol: ProviderProtocol;
    /** 高级设置：模型级 Base URL 覆盖；空串 = 继承提供商该协议 endpoint。 */
    baseUrlOverride: string;
    /** 模型分层等级：light | standard | advanced | null（自动/未分级）。 */
    tier: ProviderModelTier | null;
    /** 用户简短备注（≤60 字符）。 */
    note: string;
  };

  type EditorState = {
    entity: "provider" | "model";
    mode: "create" | "view" | "edit";
    providerId: string | null;
    modelId: string | null;
  };

  type ModelCapabilityToggleKey =
    | "supportsReasoning"
    | "supportsImageInput"
    | "supportsVideoInput"
    | "supportsAudioInput"
    | "supportsTextOutput"
    | "supportsImageOutput"
    | "supportsVideoOutput"
    | "supportsAudioOutput";

  const providerStore = useProviderStore();
  const { currentProvider, error, loading, notice, providers, saving } =
    storeToRefs(providerStore);

  // ADR 0013：右侧双一级折叠区状态（组件内受控，不持久化——配置页 tab 切走即随
  // ConfigPage 的 v-if 卸载整体重置）。expandedModelId 为当前展开"模型配置详情"
  // 的模型行；modelCreateOpen 为列表顶部的新增模型表单卡。
  // 迭代三：两一级区改为手风琴——同时至多展开一个，默认展开提供商详情。
  const providerSectionOpen = ref(true);
  const modelSectionOpen = ref(false);
  const expandedModelId = ref<string | null>(null);
  const modelCreateOpen = ref(false);
  const hasInitializedEditor = ref(false);
  const modelSaveSucceeded = ref(false);
  let modelSaveSuccessTimer: ReturnType<typeof setTimeout> | null = null;
  const toastMessage = ref<string | null>(null);
  let toastTimer: ReturnType<typeof setTimeout> | null = null;

  function showToast(message: string) {
    toastMessage.value = message;
    if (toastTimer) {
      clearTimeout(toastTimer);
    }
    toastTimer = setTimeout(() => {
      toastMessage.value = null;
      toastTimer = null;
    }, 2400);
  }

  const editorState = reactive<EditorState>({
    entity: "provider",
    mode: "view",
    providerId: null,
    modelId: null,
  });

  const providerForm = reactive<ProviderFormState>({
    name: "",
    endpoints: {
      "openai-responses": {
        enabled: false,
        baseUrl: defaultBaseUrlFor("openai-responses"),
        authType: "auto",
      },
      "openai-completions": {
        enabled: true,
        baseUrl: defaultBaseUrlFor("openai-completions"),
        authType: "auto",
      },
      "anthropic-messages": {
        enabled: false,
        baseUrl: defaultBaseUrlFor("anthropic-messages"),
        authType: "auto",
      },
    },
    apiKeyValue: "",
  });

  // D6：模型目录（/models 拉取）状态——列表/加载/错误复用 store 状态，选中与搜索为组件本地。
  const catalogSearch = ref("");
  const selectedCatalogIds = ref<string[]>([]);
  const catalogPanelOpen = ref(false);
  const catalogModalOpen = ref(false);
  const catalogLoading = computed(() => providerStore.loadingModels);
  const catalogError = computed(() => providerStore.catalogError);
  const catalogIds = computed(() => providerStore.catalogModels);

  const modelForm = reactive<ModelFormState>({
    id: null,
    name: "",
    model: "",
    contextWindowTokens: "1000000",
    maxOutputTokens: "64000",
    supportsReasoning: true,
    supportsImageInput: true,
    supportsVideoInput: false,
    supportsAudioInput: false,
    supportsTextOutput: true,
    supportsImageOutput: false,
    supportsVideoOutput: false,
    supportsAudioOutput: false,
    protocol: "openai-completions",
    baseUrlOverride: "",
    tier: null,
    note: "",
  });

  const inputCapabilityOptions = [
    {
      key: "supportsImageInput",
      label: "图片",
      icon: ImageIcon,
    },
    {
      key: "supportsVideoInput",
      label: "视频",
      icon: Video,
    },
    {
      key: "supportsAudioInput",
      label: "语音",
      icon: Mic,
    },
  ] satisfies Array<{
    key: ModelCapabilityToggleKey;
    label: string;
    icon: typeof Brain;
  }>;

  const outputCapabilityOptions = [
    {
      key: "supportsTextOutput",
      label: "文字",
      icon: Type,
    },
    {
      key: "supportsImageOutput",
      label: "图片",
      icon: ImageIcon,
    },
    {
      key: "supportsVideoOutput",
      label: "视频",
      icon: Video,
    },
    {
      key: "supportsAudioOutput",
      label: "语音",
      icon: Mic,
    },
    {
      key: "supportsReasoning",
      label: "思考模型",
      icon: Brain,
    },
  ] satisfies Array<{
    key: ModelCapabilityToggleKey;
    label: string;
    icon: typeof Brain;
  }>;

  // D1：协议徽章顺序即展示顺序；选择即代表启用该协议。
  const endpointOrder: ProviderProtocol[] = ["openai-responses", "openai-completions", "anthropic-messages"];

  /** 规范名 → 左列/视图徽标短标签（title 保留完整规范名）。 */
  function protocolBadgeLabel(protocol: ProviderProtocol) {
    switch (protocol) {
      case "openai-responses":
        return "responses";
      case "anthropic-messages":
        return "anthropic";
      default:
        return "completions";
    }
  }

  // 行尾/头部弱化图标动作钮（ADR 0013 迭代二）：小尺寸、低对比，仅 hover 增强。
  const ICON_ACTION_CLASS =
    "inline-flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-[0.35rem] bg-transparent text-stone-400 transition hover:bg-[#f7e3bf] hover:text-stone-900 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-amber-300/70 disabled:cursor-not-allowed disabled:text-stone-300 motion-reduce:transition-none";

  // D9：空闲态行尾动作簇——默认隐藏，行 hover 或键盘 focus-within 时显现。
  const HOVER_ACTIONS_CLASS =
    "flex shrink-0 items-center gap-0.5 opacity-0 invisible transition group-hover:opacity-100 group-hover:visible focus-within:opacity-100 focus-within:visible motion-reduce:transition-none";

  // ADR 0013 迭代：模型参数以 K/M 常用单位呈现（去"tokens"字样），并提供
  // 徽标式常规项一键填入（十进制口径：256K=256000，与既有默认值一致）。
  const CONTEXT_TOKEN_PRESETS = [32000, 64000, 128000, 256000, 512000, 1000000];
  const MAX_OUTPUT_TOKEN_PRESETS = [4000, 8000, 16000, 32000, 64000, 128000];
  const MODEL_TIER_OPTIONS: ReadonlyArray<{
    value: ProviderModelTier | null;
    label: string;
    hint: string;
  }> = [
    { value: null, label: "自动", hint: "按常见模型名预设自动推断；未命中时为未分级" },
    { value: "light", label: "轻量 (light)", hint: "探索、检索、轻量摘要" },
    { value: "standard", label: "标准 (standard)", hint: "常规编码与测试执行" },
    { value: "advanced", label: "高阶 (advanced)", hint: "架构设计、规划与疑难诊断" },
  ];

  function formatModelTierLabel(tier?: ProviderModelTier | null): string {
    switch (tier) {
      case "light":
        return "轻量";
      case "standard":
        return "标准";
      case "advanced":
        return "高阶";
      default:
        return "未分级";
    }
  }

  function effectiveModelTierLabel(model: Pick<ProviderModelConfig, "tier" | "model">): string | null {
    if (model.tier) {
      return formatModelTierLabel(model.tier);
    }
    const inferred = inferModelTier(model.model);
    return inferred ? `${formatModelTierLabel(inferred)}·自动` : null;
  }

  const smartRouteOverviewOpen = ref(false);

  const smartRouteEntries = computed(() => {
    const providers = providerStore.registry?.providers ?? [];
    const rank = (tier: ProviderModelTier | null): number => {
      switch (tier) {
        case "advanced":
          return 0;
        case "standard":
          return 1;
        case "light":
          return 2;
        default:
          return 3;
      }
    };
    const items: Array<{
      providerId: string;
      providerName: string;
      model: ProviderModelConfig;
      effectiveTier: ProviderModelTier | null;
      tierLabel: string;
    }> = [];
    for (const provider of providers) {
      for (const model of provider.models) {
        if (!providerStore.isInDelegationPool(provider.id, model, provider.name)) {
          continue;
        }
        const effectiveTier = model.tier ?? inferModelTier(model.model);
        const tierLabel = model.tier
          ? formatModelTierLabel(model.tier)
          : effectiveTier
            ? `${formatModelTierLabel(effectiveTier)}·自动`
            : "未分级";
        items.push({
          providerId: provider.id,
          providerName: provider.name,
          model,
          effectiveTier,
          tierLabel,
        });
      }
    }
    items.sort((a, b) => {
      const diff = rank(a.effectiveTier) - rank(b.effectiveTier);
      if (diff !== 0) return diff;
      return a.providerName.localeCompare(b.providerName) || (a.model.name || a.model.model).localeCompare(b.model.name || b.model.model);
    });
    return items;
  });

  function isModelInDelegationPool(
    providerId: string | null | undefined,
    model: Pick<ProviderModelConfig, "id" | "model">,
    providerName?: string,
  ): boolean {
    if (!providerId) {
      return false;
    }
    return providerStore.isInDelegationPool(providerId, model, providerName);
  }

  async function toggleModelDelegationPool(
    providerId: string | null | undefined,
    model: Pick<ProviderModelConfig, "id" | "model" | "name">,
    providerName?: string,
  ) {
    if (!providerId) {
      return;
    }
    try {
      const added = await providerStore.toggleDelegationPool(providerId, model, providerName);
      showToast(
        added
          ? `已加入智选：${model.name || model.model}`
          : `已移出智选：${model.name || model.model}`,
      );
    } catch (err) {
      showToast(`更新智选失败：${String(err)}`);
    }
  }

  function formatTokenUnit(value: number | null | undefined, fallback: string): string {
    const tokens = value && value > 0 ? value : null;
    if (!tokens) {
      return fallback;
    }
    if (tokens >= 1_000_000) {
      const millions = tokens / 1_000_000;
      return Number.isInteger(millions) ? `${millions}M` : `${millions.toFixed(1)}M`;
    }
    if (tokens >= 1_000) {
      const thousands = tokens / 1_000;
      return Number.isInteger(thousands) ? `${thousands}K` : `${thousands.toFixed(1)}K`;
    }
    return String(tokens);
  }

  const isProviderEntity = computed(() => editorState.entity === "provider");
  const isModelEntity = computed(() => editorState.entity === "model");
  const isCreateMode = computed(() => editorState.mode === "create");
  const isViewMode = computed(() => editorState.mode === "view");
  const isEditing = computed(
    () => editorState.mode === "create" || editorState.mode === "edit",
  );

  const detailProvider = computed(() => {
    if (editorState.providerId) {
      return providers.value.find((provider) => provider.id === editorState.providerId) ?? null;
    }

    return currentProvider.value;
  });

  const detailModel = computed(() => {
    if (editorState.entity === "model" && editorState.providerId && editorState.modelId) {
      const provider = providers.value.find((item) => item.id === editorState.providerId);
      return provider?.models.find((item) => item.id === editorState.modelId) ?? null;
    }

    const provider = detailProvider.value;
    if (!provider) {
      return null;
    }

    return provider.models.find((model) => model.id === provider.selectedModelId) ?? provider.models[0] ?? null;
  });

  const providerEnabledProtocols = computed(() =>
    endpointOrder.filter((protocol) => providerForm.endpoints[protocol].enabled),
  );

  // D5：关闭徽章时若有模型引用该协议，就地警示（不阻断）。
  const modelsReferencingDisabledProtocols = computed(() => {
    if (!isEditingProvider.value || !detailProvider.value) {
      return 0;
    }
    return detailProvider.value.models.filter((model) => {
      if (!model.protocol) {
        return false;
      }
      return !providerForm.endpoints[model.protocol]?.enabled;
    }).length;
  });

  // D6：高级设置协议下拉仅列提供商已启用协议（含当前值兜底，防回落矛盾态）。
  /*
  const modelProtocolOptions = computed<ProviderProtocol[]>(() => {
    const enabled = endpointOrder.filter(
      (protocol) =>
        detailProvider.value?.endpoints.some(
          (endpoint) => endpoint.protocol === protocol && endpoint.enabled,
        ),
    );
    if (modelForm.protocol && !enabled.includes(modelForm.protocol)) {
      return [...enabled, modelForm.protocol];
    }
    return enabled;
  });
  */

  // 高级设置 Base URL 覆盖的解析结果（placeholder 展示继承目标）。
  const resolvedModelBaseUrl = computed(() => {
    const override = modelForm.baseUrlOverride.trim();
    if (override) {
      return override;
    }
    const endpoint = detailProvider.value?.endpoints.find(
      (item) => item.protocol === modelForm.protocol && item.enabled,
    );
    return endpoint?.baseUrl ?? defaultBaseUrlFor(modelForm.protocol);
  });

  const filteredCatalogIds = computed(() => {
    const keyword = catalogSearch.value.trim().toLowerCase();
    if (!keyword) {
      return catalogIds.value;
    }
    return catalogIds.value.filter((id) => id.toLowerCase().includes(keyword));
  });

  const canAddSelectedCatalogModels = computed(
    () =>
      Boolean(detailProvider.value) &&
      modelCreateOpen.value &&
      selectedCatalogIds.value.length > 0 &&
      !catalogLoading.value,
  );

  const canDeleteProvider = computed(
    () =>
      isProviderEntity.value &&
      !isCreateMode.value &&
      providers.value.length > 1 &&
      Boolean(detailProvider.value),
  );
  // ADR 0013 迭代二：模型行尾"编辑/删除"与列表头"新增模型"同源门控——当前提供商
  // 存在且无任何表单编辑/创建进行中（空闲态）即可用；编辑期间由行级禁用兜底。
  const modelActionsIdle = computed(
    () => Boolean(detailProvider.value) && !isEditing.value && !modelCreateOpen.value,
  );
  // 提供商详情 section 的"编辑"：仅 provider 视图态可发起。
  const canEditProvider = computed(
    () => isProviderEntity.value && isViewMode.value && Boolean(detailProvider.value),
  );
  const isEditingProvider = computed(() => isProviderEntity.value && isEditing.value);
  const isEditingModel = computed(() => isModelEntity.value && isEditing.value);
  // D8：折叠不再被编辑态锁定——收起即取消编辑（见 toggle* 与 dismiss* 家族）。
  const canSaveProvider = computed(
    () =>
      isProviderEntity.value &&
      isEditing.value &&
      !saving.value &&
      Boolean(providerForm.name.trim()) &&
      providerEnabledProtocols.value.length > 0 &&
      providerEnabledProtocols.value.every(
        (protocol) => Boolean(providerForm.endpoints[protocol].baseUrl.trim()),
      ),
  );
  const canSaveModel = computed(
    () =>
      isModelEntity.value &&
      isEditing.value &&
      !saving.value &&
      Boolean(modelForm.name.trim() && modelForm.model.trim()),
  );

  // ADR 0013：页头只承载"当前提供商"上下文；实体读写面标题由两个一级折叠区自持
  // （提供商详情 / 模型列表），消除旧 editorTitle 与 section 标题的同名重复。
  const headerTitle = computed(() => {
    if (isProviderEntity.value && isCreateMode.value) {
      return "新增提供商";
    }

    return detailProvider.value?.name?.trim() || "未命名提供商";
  });

  const headerDescription =
    "一个提供商可以同时接入多种协议；选择协议徽章即代表开启，Base URL 在高级设置中维护。";

  function createEndpointRecord(
    endpoints?: ProviderProtocolEndpoint[],
  ): ProviderFormState["endpoints"] {
    const record: ProviderFormState["endpoints"] = {
      "openai-responses": {
        enabled: false,
        baseUrl: defaultBaseUrlFor("openai-responses"),
        authType: "auto",
      },
      "openai-completions": {
        enabled: false,
        baseUrl: defaultBaseUrlFor("openai-completions"),
        authType: "auto",
      },
      "anthropic-messages": {
        enabled: false,
        baseUrl: defaultBaseUrlFor("anthropic-messages"),
        authType: "auto",
      },
    };

    for (const endpoint of endpoints ?? []) {
      record[endpoint.protocol] = {
        enabled: endpoint.enabled,
        baseUrl: endpoint.baseUrl,
        // 保留既有非 auto 显式覆盖（如网关强制 Bearer），UI 不再提供切换入口。
        authType: endpoint.authType ?? "auto",
      };
    }

    return record;
  }

  function findProvider(providerId: string) {
    return providers.value.find((provider) => provider.id === providerId) ?? null;
  }

  function findModel(providerId: string, modelId: string) {
    return (
      providers.value
        .find((provider) => provider.id === providerId)
        ?.models.find((model) => model.id === modelId) ?? null
    );
  }

  function resetModelActionStates() {
    modelSaveSucceeded.value = false;
    if (modelSaveSuccessTimer) {
      clearTimeout(modelSaveSuccessTimer);
      modelSaveSuccessTimer = null;
    }
  }

  function setModelSaveSuccess() {
    modelSaveSucceeded.value = true;
    if (modelSaveSuccessTimer) {
      clearTimeout(modelSaveSuccessTimer);
    }
    modelSaveSuccessTimer = setTimeout(() => {
      modelSaveSucceeded.value = false;
      modelSaveSuccessTimer = null;
    }, 1800);
  }

  function resetProviderForm() {
    providerForm.name = "";  providerForm.endpoints = createEndpointRecord([
      {
        protocol: "openai-completions",
        enabled: true,
        baseUrl: defaultBaseUrlFor("openai-completions"),
        authType: "auto",
      },
      {
        protocol: "openai-responses",
        enabled: false,
        baseUrl: defaultBaseUrlFor("openai-responses"),
        authType: "auto",
      },
      {
        protocol: "anthropic-messages",
        enabled: false,
        baseUrl: defaultBaseUrlFor("anthropic-messages"),
        authType: "auto",
      },
    ]);
    providerForm.apiKeyValue = "";
    providerFormContextId.value = null;
  }

  function fillProviderForm(provider: ProviderConfig) {
    providerForm.name = provider.name;
    providerForm.endpoints = createEndpointRecord(provider.endpoints);
    providerForm.apiKeyValue = provider.apiKeyValue;
    // 记录表单密钥归属，目录拉取仅在该提供商上下文回传未保存 key（防跨提供商误用）。
    providerFormContextId.value = provider.id;
  }

  function resetModelForm() {
    modelForm.id = null;
    modelForm.name = "";
    modelForm.model = "";
    modelForm.contextWindowTokens = "1000000";
    modelForm.maxOutputTokens = "64000";
    modelForm.supportsReasoning = true;
    modelForm.supportsImageInput = true;
    modelForm.supportsVideoInput = false;
    modelForm.supportsAudioInput = false;
    modelForm.supportsTextOutput = true;
    modelForm.supportsImageOutput = false;
    modelForm.supportsVideoOutput = false;
    modelForm.supportsAudioOutput = false;
    // 高级设置默认值：协议默认 openai-completions；Base URL 覆盖清空（=继承）。
    const enabledProtocols = endpointOrder.filter((protocol) =>
      detailProvider.value?.endpoints.some(
        (endpoint) => endpoint.protocol === protocol && endpoint.enabled,
      ),
    );
    modelForm.protocol = enabledProtocols.includes("openai-completions")
      ? "openai-completions"
      : enabledProtocols[0] ?? "openai-completions";
    modelForm.baseUrlOverride = "";
    modelForm.tier = null;
    modelForm.note = "";
    resetCatalogState();
  }

  function toPositiveIntegerString(value: number | null | undefined) {
    return value && value > 0 ? String(value) : "";
  }

  function parseOptionalPositiveInteger(value: string) {
    const parsed = Number(value.trim());
    return Number.isFinite(parsed) && parsed > 0 ? Math.trunc(parsed) : null;
  }

  function getModelCapabilitiesFromForm(): ProviderModelCapabilities {
    return {
      ...createDefaultCapabilities(),
      contextWindowTokens: parseOptionalPositiveInteger(modelForm.contextWindowTokens) ?? 1000000,
      supportsReasoning: modelForm.supportsReasoning,
      supportsImageInput: modelForm.supportsImageInput,
      supportsVideoInput: modelForm.supportsVideoInput,
      supportsAudioInput: modelForm.supportsAudioInput,
      supportsTextOutput: modelForm.supportsTextOutput,
      supportsImageOutput: modelForm.supportsImageOutput,
      supportsVideoOutput: modelForm.supportsVideoOutput,
      supportsAudioOutput: modelForm.supportsAudioOutput,
    };
  }

  function fillModelForm(model: ProviderModelConfig) {
    const capabilities = {
      ...createDefaultCapabilities(),
      ...model.capabilities,
    };
    const userPolicy = resolveModelUserPolicy(model, capabilities);
    modelForm.id = model.id;
    modelForm.name = model.name;
    modelForm.model = model.model;
    modelForm.contextWindowTokens = toPositiveIntegerString(capabilities.contextWindowTokens);
    modelForm.maxOutputTokens = toPositiveIntegerString(userPolicy.maxOutputTokens);
    modelForm.supportsReasoning = capabilities.supportsReasoning;
    modelForm.supportsImageInput = capabilities.supportsImageInput;
    modelForm.supportsVideoInput = capabilities.supportsVideoInput;
    modelForm.supportsAudioInput = capabilities.supportsAudioInput;
    modelForm.supportsTextOutput = capabilities.supportsTextOutput;
    modelForm.supportsImageOutput = capabilities.supportsImageOutput;
    modelForm.supportsVideoOutput = capabilities.supportsVideoOutput;
    modelForm.supportsAudioOutput = capabilities.supportsAudioOutput;
    modelForm.protocol = normalizeProtocolValue(model.protocol ?? modelForm.protocol);
    modelForm.baseUrlOverride = model.baseUrl?.trim() ?? "";
    modelForm.tier = model.tier ?? null;
    modelForm.note = model.note ?? "";
    resetCatalogState();
  }

  function normalizeProtocolValue(value: unknown): ProviderProtocol {
    switch (value) {
      case "openai-responses":
      case "openai-completions":
      case "anthropic-messages":
        return value;
      default:
        return "openai-completions";
    }
  }

  // D5：徽章选择即启用；至少保留一个启用协议（最后一个不可关闭）。
  const providerAdvancedOpen = ref(false);
  const modelAdvancedOpen = ref(false);
  // 表单密钥的归属提供商（fillProviderForm 时登记）：目录拉取仅在该上下文回传未保存 key。
  const providerFormContextId = ref<string | null>(null);

  function toggleProviderProtocol(protocol: ProviderProtocol) {
    const state = providerForm.endpoints[protocol];
    if (!state.enabled) {
      state.enabled = true;
      return;
    }
    if (providerEnabledProtocols.value.length <= 1) {
      return;
    }
    state.enabled = false;
  }

  function resetCatalogState() {
    catalogSearch.value = "";
    selectedCatalogIds.value = [];
    catalogPanelOpen.value = false;
    providerStore.clearModelCatalog();
  }

  // D6（迭代五）：刷新图标按钮拉取 /models 目录；成功后自动展开下拉面板，
  // 失败保持收起——失败语义经选择器旁的 info 图标 + tooltip 呈现。
  let catalogFetchSeq = 0;

  async function fetchModelCatalog() {
    if (!detailProvider.value || catalogLoading.value) {
      return;
    }

    selectedCatalogIds.value = [];
    // D6（code-review B/P1-1）：表单中已输入但未保存的密钥仅在归属同一提供商时回传，
    // 避免把 A 的草稿密钥发往 B 的 base_url。
    const unsavedApiKey =
      providerFormContextId.value === detailProvider.value.id
        ? providerForm.apiKeyValue.trim()
        : "";
    const reqSeq = ++catalogFetchSeq;
    const requestedProviderId = detailProvider.value.id;
    const models = await providerStore.fetchModelCatalog({
      providerId: requestedProviderId,
      protocol: modelForm.protocol,
      baseUrl: resolvedModelBaseUrl.value,
      apiKey: unsavedApiKey || undefined,
    });
    if (reqSeq !== catalogFetchSeq || detailProvider.value?.id !== requestedProviderId) {
      return;
    }
    catalogPanelOpen.value = models.length > 0 && !providerStore.catalogError;
  }

  function toggleCatalogPanel() {
    if (catalogIds.value.length === 0) {
      return;
    }
    catalogPanelOpen.value = !catalogPanelOpen.value;
  }

  function toggleCatalogSelection(modelId: string) {
    const index = selectedCatalogIds.value.indexOf(modelId);
    if (index >= 0) {
      selectedCatalogIds.value.splice(index, 1);
      return;
    }
    selectedCatalogIds.value.push(modelId);
  }

  function toggleSelectAllCatalog() {
    const filtered = filteredCatalogIds.value;
    const allFilteredSelected =
      filtered.length > 0 && filtered.every((id) => selectedCatalogIds.value.includes(id));
    if (allFilteredSelected) {
      const filteredSet = new Set(filtered);
      selectedCatalogIds.value = selectedCatalogIds.value.filter((id) => !filteredSet.has(id));
    } else {
      const merged = new Set(selectedCatalogIds.value);
      for (const id of filtered) {
        merged.add(id);
      }
      selectedCatalogIds.value = [...merged];
    }
  }

  async function openCatalogModal(providerId: string) {
    const provider = findProvider(providerId);
    if (!provider) {
      return;
    }
    beginCreateModel(providerId);
    catalogModalOpen.value = true;
    catalogSearch.value = "";
    selectedCatalogIds.value = [];
    await fetchModelCatalog();
  }

  // D6：批量添加走专用 action，预去重并返回 {added, skipped}，不复用 this.error 通道。
  async function addSelectedCatalogModels() {
    const provider = detailProvider.value;
    if (!provider || selectedCatalogIds.value.length === 0) {
      return;
    }

    const result = providerStore.addModelsFromCatalog(provider.id, [...selectedCatalogIds.value], {
      protocol: modelForm.protocol,
      baseUrl: modelForm.baseUrlOverride.trim() || null,
    });

    if (result.added > 0) {
      await providerStore.saveRegistry();
    }

    if (!providerStore.error) {
      const suffix =
        result.skipped > 0
          ? `，跳过 ${result.skipped} 个已存在（同 ID 按别名折叠）`
          : "";
      providerStore.notice = `已添加 ${result.added} 个模型${suffix}。`;
      selectedCatalogIds.value = [];
      catalogModalOpen.value = false;
      catalogPanelOpen.value = false;
      if (result.added > 0 && result.lastAddedModelId) {
        beginViewModel(provider.id, result.lastAddedModelId);
      }
    }
  }

  // D8：收起即取消——任何使承载活动编辑/创建的区（或展开行）收起的翻转，
  // 都先取消该区编辑再折叠，含手风琴从另一区触发的连带收起。create 态收起 = 放弃并复位。

  function dismissModelEditing() {
    if (modelCreateOpen.value) {
      modelCreateOpen.value = false;
      resetModelForm();
      editorState.entity = "provider";
      editorState.mode = "view";
      editorState.modelId = null;
      return;
    }
    const pid = editorState.providerId;
    const mid = editorState.modelId;
    if (pid && mid && findModel(pid, mid)) {
      beginViewModel(pid, mid);
      return;
    }
    if (pid) {
      beginViewProvider(pid);
    }
  }

  function dismissProviderEditing() {
    resetProviderForm();
    if (currentProvider.value) {
      beginViewProvider(currentProvider.value.id);
      return;
    }
    // 无任何提供商：保留 create 态但允许整体收起；重新展开为空白新建表单。
  }

  function toggleProviderSection() {
    if (providerSectionOpen.value) {
      if (isEditingProvider.value) {
        dismissProviderEditing();
      }
      providerSectionOpen.value = false;
      return;
    }
    // 展开提供商区 → 手风琴连带收起模型区：先取消模型区活动编辑。
    if (modelSectionOpen.value && (isEditingModel.value || modelCreateOpen.value)) {
      dismissModelEditing();
    }
    providerSectionOpen.value = true;
    modelSectionOpen.value = false;
  }

  function toggleModelSection() {
    if (modelSectionOpen.value) {
      if (isEditingModel.value || modelCreateOpen.value) {
        dismissModelEditing();
      }
      modelSectionOpen.value = false;
      return;
    }
    // 展开模型列表区 → 手风琴连带收起提供商区：先取消提供商区活动编辑。
    if (providerSectionOpen.value && isEditingProvider.value) {
      dismissProviderEditing();
    }
    modelSectionOpen.value = true;
    providerSectionOpen.value = false;
  }

  // D8：模型行点击——编辑中再次点击该行 → 先取消编辑再收起回落提供商视图；
  // 点击其他行先取消当前编辑/创建卡再展开目标；空闲态行为不变。
  function toggleModelRow(providerId: string, modelId: string) {
    if (isEditingProvider.value) {
      return;
    }
    if (expandedModelId.value === modelId) {
      if ((isEditingModel.value && editorState.modelId === modelId) || modelCreateOpen.value) {
        dismissModelEditing();
      }
      beginViewProvider(providerId);
      return;
    }
    if (isEditingModel.value || modelCreateOpen.value) {
      dismissModelEditing();
    }
    beginViewModel(providerId, modelId);
  }

  function beginViewProvider(providerId: string, clearNotice = false) {
    const provider = findProvider(providerId);
    if (!provider) {
      return;
    }

    if (clearNotice) {
      providerStore.clearNotice();
    }
    resetModelActionStates();
    providerStore.selectProvider(providerId);
    expandedModelId.value = null;
    modelCreateOpen.value = false;
    editorState.entity = "provider";
    editorState.mode = "view";
    editorState.providerId = providerId;
    editorState.modelId = null;
  }

  function beginViewModel(providerId: string, modelId: string, clearNotice = false) {
    const provider = findProvider(providerId);
    const model = findModel(providerId, modelId);
    if (!provider || !model) {
      return;
    }

    if (clearNotice) {
      providerStore.clearNotice();
    }
    resetModelActionStates();
    providerStore.selectModel(providerId, modelId);
    expandedModelId.value = modelId;
    modelCreateOpen.value = false;
    editorState.entity = "model";
    editorState.mode = "view";
    editorState.providerId = providerId;
    editorState.modelId = modelId;
  }

  function beginCreateProvider() {
    providerStore.clearNotice();
    resetModelActionStates();
    resetProviderForm();
    // P1 修复（review A）：折叠态进入创建/编辑时自动展开，杜绝"表单不可见+折叠锁死"。
    // 迭代三：手风琴互斥——提供商区展开时收起模型列表区。
    providerSectionOpen.value = true;
    modelSectionOpen.value = false;
    expandedModelId.value = null;
    modelCreateOpen.value = false;
    editorState.entity = "provider";
    editorState.mode = "create";
    editorState.providerId = null;
    editorState.modelId = null;
  }

  function beginEditProvider(providerId: string) {
    const provider = findProvider(providerId);
    if (!provider) {
      return;
    }

    resetModelActionStates();
    providerStore.selectProvider(providerId);
    fillProviderForm(provider);
    providerSectionOpen.value = true;
    modelSectionOpen.value = false;
    expandedModelId.value = null;
    modelCreateOpen.value = false;
    editorState.entity = "provider";
    editorState.mode = "edit";
    editorState.providerId = providerId;
    editorState.modelId = null;
  }

  function beginCreateModel(providerId: string) {
    const provider = findProvider(providerId);
    if (!provider) {
      return;
    }

    resetModelActionStates();
    providerStore.selectProvider(providerId);
    resetModelForm();
    modelSectionOpen.value = true;
    providerSectionOpen.value = false;
    modelCreateOpen.value = true;
    expandedModelId.value = null;
    editorState.entity = "model";
    editorState.mode = "create";
    editorState.providerId = providerId;
    editorState.modelId = null;
  }

  function beginEditModel(providerId: string, modelId: string) {
    const provider = findProvider(providerId);
    const model = findModel(providerId, modelId);
    if (!provider || !model) {
      return;
    }

    resetModelActionStates();
    providerStore.selectModel(providerId, modelId);
    fillModelForm(model);
    modelSectionOpen.value = true;
    providerSectionOpen.value = false;
    modelCreateOpen.value = false;
    expandedModelId.value = modelId;
    editorState.entity = "model";
    editorState.mode = "edit";
    editorState.providerId = providerId;
    editorState.modelId = modelId;
  }

  function cancelEditing() {
    if (isProviderEntity.value) {
      if (detailProvider.value) {
        beginViewProvider(detailProvider.value.id);
        return;
      }

      beginCreateProvider();
      return;
    }

    if (editorState.providerId && detailModel.value) {
      beginViewModel(editorState.providerId, detailModel.value.id);
      return;
    }

    if (detailProvider.value) {
      beginViewProvider(detailProvider.value.id);
      return;
    }

    beginCreateProvider();
  }

  function buildProviderEndpoints(): ProviderProtocolEndpoint[] {
    return endpointOrder.map((protocol) => ({
      protocol,
      enabled: providerForm.endpoints[protocol].enabled,
      baseUrl: providerForm.endpoints[protocol].baseUrl.trim() || defaultBaseUrlFor(protocol),
      authType: providerForm.endpoints[protocol].authType,
    }));
  }

  async function saveProviderForm() {
    const name = providerForm.name.trim();
    if (!name) {
      return;
    }

    const wasCreate = editorState.mode === "create";
    let providerId = editorState.providerId;
    if (wasCreate) {
      providerId = providerStore.addProvider() ?? null;
      // P1-2 防护：create 首次落地后切换为 edit，失败重试复用同一 providerId，
      // 不再二次 addProvider 产生孤儿半配置提供商。
      if (providerId) {
        editorState.mode = "edit";
        editorState.providerId = providerId;
      }
    }
    if (!providerId) {
      return;
    }

    const endpoints = buildProviderEndpoints();
    // D5（code-review A/P2-1）：既有主协议仍启用时保持其首位，避免勾选新徽章
    // （如 openai-responses）静默翻转提供商主协议/base_url 与新模型的默认协议。
    const enabledProtocols = endpoints.filter((item) => item.enabled).map((item) => item.protocol);
    const previousPrimary = findProvider(providerId)?.protocol;
    const supportedProtocols =
      previousPrimary && enabledProtocols.includes(previousPrimary)
        ? [
            previousPrimary,
            ...enabledProtocols.filter((protocol) => protocol !== previousPrimary),
          ]
        : enabledProtocols;
    const primaryProtocol = supportedProtocols[0] ?? "openai-completions";
    const primaryEndpoint = endpoints.find((item) => item.protocol === primaryProtocol);

    providerStore.updateProviderField(providerId, "name", name);
    providerStore.updateProviderField(providerId, "supportedProtocols", supportedProtocols);
    providerStore.updateProviderField(providerId, "endpoints", endpoints);
    providerStore.updateProviderField(providerId, "protocol", primaryProtocol);
    providerStore.updateProviderField(
      providerId,
      "baseUrl",
      primaryEndpoint?.baseUrl ?? defaultBaseUrlFor(primaryProtocol),
    );
    providerStore.updateProviderField(providerId, "authType", primaryEndpoint?.authType ?? "auto");
    providerStore.updateProviderField(providerId, "apiKeyValue", providerForm.apiKeyValue.trim());

    await providerStore.saveRegistry();

    if (!providerStore.error) {
      providerStore.notice = wasCreate ? "提供商已新增。" : "提供商已更新。";
      beginViewProvider(providerId);
    }
  }

  async function removeCurrentProvider() {
    if (!detailProvider.value) {
      return;
    }

    const removingId = detailProvider.value.id;
    providerStore.removeProvider(removingId);
    await providerStore.saveRegistry();

    if (providerStore.error) {
      return;
    }

    showToast("提供商已删除。");
    const nextProvider = providers.value[0] ?? null;

    if (nextProvider) {
      beginViewProvider(nextProvider.id);
    } else {
      beginCreateProvider();
    }
  }

  async function saveModelForm() {
    if (!editorState.providerId) {
      return;
    }

    const name = modelForm.name.trim();
    const modelIdValue = modelForm.model.trim();
    if (!name || !modelIdValue) {
      return;
    }

    if (Array.from(modelForm.note).length > MODEL_NOTE_MAX_CHARS) {
      showToast(`简短备注最多 ${MODEL_NOTE_MAX_CHARS} 个字符，请裁剪后再保存`);
      return;
    }

    const payloadId = editorState.mode === "edit" && modelForm.id ? modelForm.id : `model-${crypto.randomUUID?.() ?? Date.now()}`;
    const capabilities = getModelCapabilitiesFromForm();
    const userPolicy = resolveModelUserPolicy(
      {
        temperature: 0,
        maxOutputTokens: parseOptionalPositiveInteger(modelForm.maxOutputTokens) ?? 64000,
        reasoningEffort: null,
        reasoningBudgetTokens: null,
      },
      capabilities,
    );

    const savedModel = providerStore.upsertModel(
      editorState.providerId,
      buildProviderModelConfig(
        {
          id: payloadId,
          name,
          model: modelIdValue,
          // D6 高级设置：模型级协议（默认 openai-completions）+ Base URL 覆盖。
          protocol: modelForm.protocol,
          baseUrl: modelForm.baseUrlOverride.trim() || null,
          tier: modelForm.tier,
          note: normalizeModelNote(modelForm.note),
        },
        resolveCapabilityDeclaration(
          modelForm.protocol,
          modelIdValue,
          "custom",
          capabilities,
        ),
        userPolicy,
      ),
    );
    if (!savedModel) {
      return;
    }
    providerStore.selectModel(editorState.providerId, savedModel.id);

    await providerStore.saveRegistry();

    if (!providerStore.error) {
      providerStore.notice = editorState.mode === "edit" ? "模型已更新。" : "模型已新增。";
      beginViewModel(editorState.providerId, savedModel.id);
      setModelSaveSuccess();
    }
  }

  // ADR 0013 迭代二：删除动作移至模型行尾，可对任意行直接触发（编辑锁期间行整体禁用）。
  async function removeModelById(providerId: string | null, modelId: string) {
    const targetProviderId = providerId ?? editorState.providerId;
    if (!targetProviderId || !findModel(targetProviderId, modelId)) {
      return;
    }

    const wasActiveModel = isModelEntity.value && editorState.modelId === modelId;
    providerStore.removeModel(targetProviderId, modelId);
    await providerStore.saveRegistry();

    if (providerStore.error) {
      return;
    }

    providerStore.notice = "模型已删除。";
    if (wasActiveModel || expandedModelId.value === modelId) {
      beginViewProvider(targetProviderId);
    }
  }

  function toggleCapability(key: ModelCapabilityToggleKey) {
    modelForm[key] = !modelForm[key];
  }

  watch(
    [providers, loading],
    ([providerList, isLoading]) => {
      if (hasInitializedEditor.value || isLoading) {
        return;
      }

      hasInitializedEditor.value = true;
      const initialProvider = currentProvider.value ?? providerList[0] ?? null;
      if (initialProvider) {
        beginViewProvider(initialProvider.id);
        return;
      }

      beginCreateProvider();
    },
    { immediate: true },
  );

  onBeforeUnmount(() => {
    if (modelSaveSuccessTimer) {
      clearTimeout(modelSaveSuccessTimer);
    }
    if (toastTimer) {
      clearTimeout(toastTimer);
    }
  });

  return {
    providerStore,
    currentProvider,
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
    showToast,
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
    isModelEntity,
    isCreateMode,
    isViewMode,
    isEditing,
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
    beginViewModel,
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
    resolveCapabilityDeclaration,
    resolveModelUserPolicy,
  };
}

// 协议规范名（wire 值，与后端 ProviderProtocol serde rename 一致）。
// 反序列化兼容旧值：openai → openai-completions、anthropic → anthropic-messages，
// 未知值回落 openai-completions（见 stores/providers.ts 的 normalizeLegacyProtocol）。
export type ProviderProtocol = "openai-responses" | "openai-completions" | "anthropic-messages";

export type ProviderAuthType = "auto" | "bearer" | "x-api-key";

export type ProviderReasoningEffort = "low" | "medium" | "high" | "max";

export type ProviderModelTier = "workhorse" | "flagship";

export type ProviderCapabilityPresetId =
  | "auto"
  | "open-ai-chat"
  | "open-ai-reasoning"
  | "anthropic-thinking"
  | "deepseek-chat"
  | "deepseek-reasoner"
  | "custom";

export type ProviderProtocolEndpoint = {
  protocol: ProviderProtocol;
  enabled: boolean;
  baseUrl: string;
  authType: ProviderAuthType;
};

export type ProviderModelCapabilities = {
  contextWindowTokens: number | null;
  supportsTools?: boolean;
  supportsStreaming?: boolean;
  supportsReasoning: boolean;
  supportsImageInput: boolean;
  supportsVideoInput: boolean;
  supportsAudioInput: boolean;
  supportsTextOutput: boolean;
  supportsImageOutput: boolean;
  supportsVideoOutput: boolean;
  supportsAudioOutput: boolean;
};

export type ProviderModelCapabilityDeclaration = {
  capabilityPreset: ProviderCapabilityPresetId;
  capabilities: ProviderModelCapabilities;
};

export type ProviderModelUserPolicy = {
  temperature: number;
  maxOutputTokens: number;
  reasoningEffort: ProviderReasoningEffort | null;
  reasoningBudgetTokens: number | null;
};

export type ProviderModelUserConfig = ProviderModelUserPolicy;

export type ProviderModelIdentity = {
  id: string;
  name: string;
  model: string;
  protocol?: ProviderProtocol | null;
  /** 模型级 Base URL 覆盖；空串/空白在规范化时折叠为 null（= 继承提供商解析值）。 */
  baseUrl?: string | null;
  /** 模型算力定位等级（两级：workhorse 主力 | flagship 旗舰，兼容旧别名 light/standard/advanced）；缺席/null 表示按预设自动推断（未命中时未分级）。 */
  tier?: ProviderModelTier | null;
  /** 用户填写的模型简短备注（单行、上限 60 字符），注入智选上下文供主模型参考。 */
  note?: string | null;
  /** 用户自定义的模型别名（单行、上限 32 字符），用于界面展示（优先于原名称）。 */
  alias?: string | null;
};

export type ProviderModelConfig = ProviderModelIdentity &
  ProviderModelCapabilityDeclaration &
  ProviderModelUserPolicy;

export type ProviderConfig = {
  id: string;
  name: string;
  protocol: ProviderProtocol;
  baseUrl: string;
  authType: ProviderAuthType;
  supportedProtocols: ProviderProtocol[];
  endpoints: ProviderProtocolEndpoint[];
  apiKeyEnvVar: string;
  apiKeyValue: string;
  apiKeyPresent: boolean;
  models: ProviderModelConfig[];
  selectedModelId: string | null;
};

export type ProviderRegistry = {
  providers: ProviderConfig[];
  selectedProviderId: string | null;
  /**
   * PA-172 §2.2：上游调用策略（camelCase 与 Rust `ProviderRegistryView.upstreamPolicy` 对齐）。
   *
   * 可选：缺省 ⇒ 后端回落 45000/5/30000（G2 默认零行为变更）。声明在此是为了让
   * 「读入 → 修改 → 保存」整链不丢字段（否则前端保存会把策略静默清空）。
   */
  upstreamPolicy?: {
    requestTimeoutMs: number;
    decisionMaxAttempts: number;
    retryBudgetMs: number;
  };
  /**
   * PA-172 §2.2：跨 provider 故障转移候选链（provider id 列表，保序）。
   *
   * 可选：缺省/空数组 ⇒ 关闭换手（G2）。链长上限 8，卫生（未知/重复/自身）由后端解析时判定。
   */
  failoverProviderIds?: string[];
  /** 优选模型 id 列表（与 TUI Ctrl+F 共享 providers.json 单一真源）。 */
  preferredModelIds?: string[];
  /** Lead 智选（Smart Route）允许为子智能体/队友选用的模型列表（与 TUI Ctrl+P 共享 providers.json 单一真源）。 */
  delegationPool?: string[];
};

/**
 * 会话级模型选择的 IPC 载荷（`set_session_model_selection`，camelCase 与 Tauri 参数名逐字对齐）。
 *
 * 为什么与 `providers.json` 的 `selectedModelId` 分开：前者是**用户级偏好**（落盘、跨重启），
 * 后者是**本进程内该会话的「已选未用」**（不落盘）。两者语义不同，混用会让「界面说切了、
 * 这一轮仍用旧模型」重新变成不可判定的状态。
 */
export type SessionModelSelectionRequest = {
  sessionId: string;
  providerId: string;
  modelId: string;
  /** 未指定交给 provider 默认（`null`），不是「降到最低档」。 */
  reasoningEffort: ProviderReasoningEffort | null;
};

export type ApiKeyWriteResult = {
  providerId: string;
  envVarName: string;
  storedToUserScope: boolean;
};

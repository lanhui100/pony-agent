import { defineStore } from "pinia";
import { isTauriAvailable, safeInvoke } from "@/lib/tauri";
import { getFrontendRecorderStats } from "@/lib/frontend-flight-recorder";
import type {
  ProviderAuthType,
  ProviderCapabilityPresetId,
  ProviderConfig,
  ProviderModelCapabilities,
  ProviderModelCapabilityDeclaration,
  ProviderModelConfig,
  ProviderModelIdentity,
  ProviderModelTier,
  ProviderModelUserPolicy,
  ProviderProtocol,
  ProviderProtocolEndpoint,
  ProviderReasoningEffort,
  ProviderRegistry,
  SessionModelSelectionRequest,
} from "@/types/provider";

const DEFAULT_CONTEXT_WINDOW_TOKENS = 1000000;
const DEFAULT_MAX_OUTPUT_TOKENS = 64000;

// 选择态（当前提供商/模型/思考强度）都是用户级偏好：落盘前在同一个时间窗口内合并，
// 连续点击只写一次 providers.json；需要立即收尾时调用 flushRegistryPersist。
const REGISTRY_PERSIST_DEBOUNCE_MS = 200;
let registryPersistTimer: ReturnType<typeof setTimeout> | null = null;
let registryPersistChain: Promise<void> = Promise.resolve();

// 协议家族（能力目录匹配用）：openai 族 = completions + responses 两值。
type ProviderProtocolFamily = "openai" | "anthropic";

/**
 * 取「当前会话 id」用于会话级模型选择写入。
 *
 * 为什么读 flight recorder 而不是 `useRuntimeStore()`：`runtime` store 已经静态依赖本 store
 * （`runtime/orchestration.ts` → `useProviderStore`），本文件再反向 import 就是环。
 * flight recorder 是 lib 层（只依赖 `@/lib/tauri`）里**唯一**已被各会话切换点统一重绑
 * （submit / switchSession / enterFreshSession）的当前会话事实，故借它读，不新造第二份真相。
 *
 * 返回 `null` 表示「尚无绑定会话」：此时**不写**会话级 registry。首轮之前的模型切换
 * 不需要它——下一跳的显式 `provider_id/model_id` 本来就是新选择。
 */
function activeSessionIdForModelSelection(): string | null {
  const bound = getFrontendRecorderStats().activeSessionId?.trim();
  return bound && bound.length > 0 ? bound : null;
}

/**
 * 契约 §1.1 / A6：把「已选未用」写进宿主进程内的会话级两态状态（fail-soft）。
 *
 * 三种跳过都**不是**错误：无 Tauri（浏览器预览）、无会话绑定、宿主拒绝空身份。
 * 失败一律只 `console.warn`——本地落盘已完成，用户的选择没丢，丢的只是「下一跳立即生效」。
 */
async function publishSessionModelSelection(request: {
  sessionId: string | null;
  providerId: string;
  modelId: string;
  reasoningEffort: ProviderReasoningEffort | null;
}): Promise<void> {
  const sessionId = request.sessionId?.trim();
  if (!sessionId || !isTauriAvailable()) {
    return;
  }

  try {
    const payload: SessionModelSelectionRequest = {
      sessionId,
      providerId: request.providerId,
      modelId: request.modelId,
      reasoningEffort: request.reasoningEffort,
    };
    await safeInvoke<void>("set_session_model_selection", payload);
  } catch (error) {
    // 契约 A6：IPC 失败不抛错、不回滚本地落盘。
    console.warn("[providers] 会话级模型选择写入失败（已落盘，下一跳可能仍用旧模型）", {
      sessionId,
      providerId: request.providerId,
      modelId: request.modelId,
      error: String(error),
    });
  }
}

export function protocolFamilyOf(protocol: ProviderProtocol): ProviderProtocolFamily {
  return protocol === "anthropic-messages" ? "anthropic" : "openai";
}

export function isAnthropicProtocol(protocol: ProviderProtocol): boolean {
  return protocolFamilyOf(protocol) === "anthropic";
}

// D1：旧值规范化单点。旧 providers.json/旧 trace 的 openai/anthropic 映射到规范名，
// 未知值一律回落 openai-completions，杜绝未知名继续在内存态扩散。
export function normalizeLegacyProtocol(value: unknown): ProviderProtocol {
  switch (value) {
    case "openai-responses":
    case "openai-completions":
    case "anthropic-messages":
      return value;
    case "anthropic":
      return "anthropic-messages";
    default:
      // 含旧值 "openai" 与一切未知值。
      return "openai-completions";
  }
}

type CapabilityFactCatalogEntry = {
  /** 家族标签（非 wire 值）：openai 族两值均可命中 openai 条目。 */
  protocol?: ProviderProtocolFamily;
  patterns: string[];
  preset: Exclude<ProviderCapabilityPresetId, "auto" | "custom">;
};

const CAPABILITY_CATALOG: CapabilityFactCatalogEntry[] = [
  {
    protocol: "anthropic",
    patterns: ["claude-3-7", "claude-sonnet-4", "claude-opus-4"],
    preset: "anthropic-thinking",
  },
  {
    protocol: "openai",
    patterns: ["gpt-5", "gpt-5.4", "gpt-5.5", "o1", "o3", "reason"],
    preset: "open-ai-reasoning",
  },
  {
    protocol: "openai",
    patterns: ["gpt-4.1", "vision"],
    preset: "open-ai-chat",
  },
  {
    protocol: "openai",
    patterns: ["deepseek-reasoner", "deepseek-r1", "deepseek-v4-pro"],
    preset: "deepseek-reasoner",
  },
  {
    protocol: "openai",
    patterns: ["deepseek-chat", "deepseek-v4-flash"],
    preset: "deepseek-chat",
  },
];

export const ALL_PROVIDER_PROTOCOLS: ProviderProtocol[] = [
  "openai-responses",
  "openai-completions",
  "anthropic-messages",
];

export function defaultBaseUrlFor(protocol: ProviderProtocol) {
  return isAnthropicProtocol(protocol)
    ? "https://api.anthropic.com/v1"
    : "https://api.openai.com/v1";
}

// D1：UI 不再暴露认证方式选择；新建 endpoint 一律写 auto，由后端按家族解析；
// 既有非 auto 值在 normalizeEndpoints 中保留、不被静默改写。
function defaultAuthTypeFor(_protocol: ProviderProtocol): ProviderAuthType {
  return "auto";
}

function createDefaultEndpoint(
  protocol: ProviderProtocol,
  overrides: Partial<ProviderProtocolEndpoint> = {},
): ProviderProtocolEndpoint {
  return {
    protocol,
    enabled: false,
    baseUrl: defaultBaseUrlFor(protocol),
    authType: defaultAuthTypeFor(protocol),
    ...overrides,
  };
}

function getDefaultEndpoints(): ProviderProtocolEndpoint[] {
  return [
    createDefaultEndpoint("openai-completions", { enabled: true, authType: "auto" }),
    createDefaultEndpoint("openai-responses"),
    createDefaultEndpoint("anthropic-messages"),
  ];
}

export function createDefaultCapabilities(): ProviderModelCapabilities {
  return {
    contextWindowTokens: DEFAULT_CONTEXT_WINDOW_TOKENS,
    supportsTools: true,
    supportsStreaming: true,
    supportsReasoning: true,
    supportsImageInput: true,
    supportsVideoInput: false,
    supportsAudioInput: false,
    supportsTextOutput: true,
    supportsImageOutput: false,
    supportsVideoOutput: false,
    supportsAudioOutput: false,
  };
}

export function createDefaultModelUserPolicy(): ProviderModelUserPolicy {
  return {
    temperature: 0,
    maxOutputTokens: DEFAULT_MAX_OUTPUT_TOKENS,
    reasoningEffort: null,
    reasoningBudgetTokens: null,
  };
}

function getSafeCapabilities(
  capabilities: Partial<ProviderModelCapabilities> | null | undefined,
): ProviderModelCapabilities {
  return {
    ...createDefaultCapabilities(),
    ...(capabilities ?? {}),
  };
}

function normalizeCapabilityPresetId(
  preset: ProviderCapabilityPresetId | string | null | undefined,
  protocol: ProviderProtocol,
  modelIdValue: string,
): ProviderCapabilityPresetId {
  switch (preset) {
    case "auto":
    case "open-ai-chat":
    case "open-ai-reasoning":
    case "anthropic-thinking":
    case "deepseek-chat":
    case "deepseek-reasoner":
    case "custom":
      return preset;
    case "openai-chat":
      return "open-ai-chat";
    case "openai-reasoning":
      return "open-ai-reasoning";
    default:
      return inferCapabilityPreset(protocol, modelIdValue);
  }
}

function inferCapabilityPreset(
  protocol: ProviderProtocol,
  modelIdValue: string,
): Exclude<ProviderCapabilityPresetId, "custom"> {
  const lower = modelIdValue.toLowerCase();

  // 家族匹配：openai-completions 与 openai-responses 均可命中 "openai" 条目。
  const family = protocolFamilyOf(protocol);
  const matched = CAPABILITY_CATALOG.find(
    (entry) =>
      (!entry.protocol || entry.protocol === family) &&
      entry.patterns.some((pattern) => lower.includes(pattern)),
  );
  if (matched) {
    return matched.preset;
  }

  if (isAnthropicProtocol(protocol)) {
    return "anthropic-thinking";
  }

  return "auto";
}

function createCapabilities(
  overrides: Partial<ProviderModelCapabilities>,
): ProviderModelCapabilities {
  return {
    ...createDefaultCapabilities(),
    ...overrides,
  };
}

function capabilitiesForPreset(
  preset: Exclude<ProviderCapabilityPresetId, "custom">,
  protocol: ProviderProtocol,
  modelIdValue: string,
): ProviderModelCapabilities {
  const inferredPreset =
    preset === "auto" ? inferCapabilityPreset(protocol, modelIdValue) : preset;

  switch (inferredPreset) {
    case "open-ai-chat":
      return createCapabilities({
        supportsReasoning: false,
        supportsImageInput: true,
        supportsTextOutput: true,
      });
    case "open-ai-reasoning":
      return createCapabilities({
        supportsReasoning: true,
        supportsImageInput: false,
        supportsTextOutput: true,
      });
    case "anthropic-thinking":
      return createCapabilities({
        supportsReasoning: true,
        supportsImageInput: true,
        supportsTextOutput: true,
      });
    case "deepseek-chat":
      return createCapabilities({
        supportsReasoning: false,
        supportsImageInput: false,
        supportsTextOutput: true,
      });
    case "deepseek-reasoner":
      return createCapabilities({
        supportsReasoning: true,
        supportsImageInput: false,
        supportsTextOutput: true,
      });
    case "auto":
      return createCapabilities({
        supportsReasoning: true,
        supportsImageInput: true,
      });
    default:
      return capabilitiesForPreset("auto", protocol, modelIdValue);
  }
}

function normalizeNullablePositiveInteger(
  value: number | null | undefined,
): number | null {
  if (!Number.isFinite(value) || !value || value <= 0) {
    return null;
  }

  return Math.trunc(value);
}

function createId(prefix: string) {
  if (typeof crypto !== "undefined" && "randomUUID" in crypto) {
    return `${prefix}-${crypto.randomUUID()}`;
  }

  return `${prefix}-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`;
}

function deriveEnvVarName(providerName: string) {
  const envName = providerName
    .trim()
    .replace(/[^a-zA-Z0-9]+/g, "_")
    .replace(/^_+|_+$/g, "")
    .toUpperCase();

  return envName ? `${envName}_API_KEY` : "CUSTOM_PROVIDER_API_KEY";
}

function normalizeReasoningEffort(
  value: ProviderReasoningEffort | null | undefined,
): ProviderReasoningEffort | null {
  switch (value) {
    case "low":
    case "medium":
    case "high":
    case "max":
      return value;
    default:
      return null;
  }
}

function normalizeProtocolArray(
  supportedProtocols: ProviderProtocol[] | null | undefined,
  endpoints: ProviderProtocolEndpoint[],
  legacyProtocol: ProviderProtocol,
) {
  // 入口统一过 normalizeLegacyProtocol：旧值/未知值先折叠为规范名再去重。
  const fromList = (supportedProtocols ?? [])
    .map((value) => normalizeLegacyProtocol(value))
    .filter((value, index, list) => list.indexOf(value) === index);
  const fromEndpoints = endpoints
    .filter((item) => item.enabled)
    .map((item) => item.protocol);
  const merged = [...new Set([...fromList, ...fromEndpoints])];
  return merged.length ? merged : [normalizeLegacyProtocol(legacyProtocol)];
}

function normalizeEndpoints(
  provider: Pick<
    ProviderConfig,
    "protocol" | "baseUrl" | "authType"
  > &
    Partial<Pick<ProviderConfig, "endpoints" | "supportedProtocols">>,
): ProviderProtocolEndpoint[] {
  const defaults = getDefaultEndpoints();
  const providerProtocol = normalizeLegacyProtocol(provider.protocol);
  // 旧文件 endpoint 可能携带 legacy 协议名：先映射到规范名再合并（首个优先），
  // 防止 openai/openai-completions 双条目在规范化后重复出现。
  const existingByProtocol = new Map<ProviderProtocol, ProviderProtocolEndpoint>();
  for (const item of provider.endpoints ?? []) {
    const canonical = normalizeLegacyProtocol(item?.protocol);
    if (!existingByProtocol.has(canonical)) {
      existingByProtocol.set(canonical, { ...item, protocol: canonical });
    }
  }

  const entries = defaults.map((defaultEntry) => {
    const existing = existingByProtocol.get(defaultEntry.protocol);
    if (existing) {
      return {
        protocol: defaultEntry.protocol,
        enabled: Boolean(existing.enabled),
        baseUrl: existing.baseUrl?.trim() || defaultEntry.baseUrl,
        authType: existing.authType ?? defaultEntry.authType,
      };
    }

    const enabled =
      (provider.supportedProtocols ?? []).some(
        (value) => normalizeLegacyProtocol(value) === defaultEntry.protocol,
      ) || providerProtocol === defaultEntry.protocol;
    const baseUrl =
      providerProtocol === defaultEntry.protocol && provider.baseUrl?.trim()
        ? provider.baseUrl.trim()
        : defaultEntry.baseUrl;
    const authType =
      providerProtocol === defaultEntry.protocol
        ? provider.authType ?? defaultEntry.authType
        : defaultEntry.authType;

    return {
      ...defaultEntry,
      enabled,
      baseUrl,
      authType,
    };
  });

  return entries;
}

function getProviderProtocol(provider: ProviderConfig, model?: ProviderModelConfig | null) {
  if (model?.protocol) {
    return model.protocol;
  }

  const supported = provider.supportedProtocols.find((item) =>
    provider.endpoints.some((endpoint) => endpoint.protocol === item && endpoint.enabled),
  );
  return supported ?? provider.protocol;
}

function normalizeCapabilitiesForPersistence(
  capabilities: ProviderModelCapabilities,
): ProviderModelCapabilities {
  return {
    contextWindowTokens:
      normalizeNullablePositiveInteger(capabilities.contextWindowTokens) ??
      DEFAULT_CONTEXT_WINDOW_TOKENS,
    supportsTools: capabilities.supportsTools ?? true,
    supportsStreaming: capabilities.supportsStreaming ?? true,
    supportsReasoning: capabilities.supportsReasoning,
    supportsImageInput: capabilities.supportsImageInput,
    supportsVideoInput: capabilities.supportsVideoInput,
    supportsAudioInput: capabilities.supportsAudioInput,
    supportsTextOutput: capabilities.supportsTextOutput ?? true,
    supportsImageOutput: capabilities.supportsImageOutput,
    supportsVideoOutput: capabilities.supportsVideoOutput,
    supportsAudioOutput: capabilities.supportsAudioOutput,
  };
}

/**
 * 窗口显式声明优先：模型上已填写的正数窗口压过预设默认值，预设只补缺。
 *
 * 与 Rust `config.rs::normalize_model_capabilities` 同口径（ADR
 * 2026-11-14-model-declared-context-window-precedence）：布尔能力仍由预设决定，
 * 唯一例外是逐模型的上下文长度。此处若不保留，桌面端加载/保存会把用户手填的
 * 窗口改回 `DEFAULT_CONTEXT_WINDOW_TOKENS`，后端随即按错的窗口算上下文占用。
 */
function withDeclaredContextWindow(
  presetCapabilities: ProviderModelCapabilities,
  declared: Partial<ProviderModelCapabilities> | null | undefined,
): ProviderModelCapabilities {
  const declaredWindow = normalizeNullablePositiveInteger(declared?.contextWindowTokens);

  return declaredWindow === null
    ? presetCapabilities
    : { ...presetCapabilities, contextWindowTokens: declaredWindow };
}

export function resolveCapabilityDeclaration(
  protocol: ProviderProtocol,
  modelIdValue: string,
  preset: ProviderCapabilityPresetId,
  capabilities: Partial<ProviderModelCapabilities> | null | undefined,
): ProviderModelCapabilityDeclaration {
  if (preset !== "custom") {
    return {
      capabilityPreset: preset,
      capabilities: normalizeCapabilitiesForPersistence(
        withDeclaredContextWindow(
          capabilitiesForPreset(preset, protocol, modelIdValue),
          capabilities,
        ),
      ),
    };
  }

  const normalized = getSafeCapabilities(capabilities);

  return {
    capabilityPreset: preset,
    capabilities: normalizeCapabilitiesForPersistence({
      ...normalized,
      contextWindowTokens: normalizeNullablePositiveInteger(
        normalized.contextWindowTokens,
      ),
    }),
  };
}

export function resolveModelCapabilityDeclaration(
  model: Pick<
    ProviderModelConfig,
    "model" | "capabilityPreset" | "capabilities" | "protocol"
  >,
  protocol: ProviderProtocol,
): ProviderModelCapabilityDeclaration {
  const resolvedProtocol = model.protocol ?? protocol;
  const capabilityPreset = normalizeCapabilityPresetId(
    model.capabilityPreset,
    resolvedProtocol,
    model.model,
  );
  return resolveCapabilityDeclaration(
    resolvedProtocol,
    model.model,
    capabilityPreset,
    model.capabilities,
  );
}

export function resolveModelUserPolicy(
  model: Pick<
    ProviderModelConfig,
    | "temperature"
    | "maxOutputTokens"
    | "reasoningEffort"
    | "reasoningBudgetTokens"
  >,
  capabilities: ProviderModelCapabilities,
): ProviderModelUserPolicy {
  return {
    temperature: model.temperature ?? 0,
    maxOutputTokens:
      normalizeNullablePositiveInteger(model.maxOutputTokens) ??
      DEFAULT_MAX_OUTPUT_TOKENS,
    reasoningEffort: capabilities.supportsReasoning
      ? normalizeReasoningEffort(model.reasoningEffort)
      : null,
    reasoningBudgetTokens: capabilities.supportsReasoning
      ? normalizeNullablePositiveInteger(model.reasoningBudgetTokens)
      : null,
  };
}

export function normalizeModelTier(
  tier: unknown,
): ProviderModelTier | null {
  if (typeof tier !== "string") {
    return null;
  }
  const normalized = tier.trim().toLowerCase();
  if (normalized === "workhorse" || normalized === "light" || normalized === "standard") {
    return "workhorse";
  }
  if (normalized === "flagship" || normalized === "advanced") {
    return "flagship";
  }
  return null;
}

export const MODEL_NOTE_MAX_CHARS = 60;

// 剔除非空白控制字符（Cc）与不可见 Unicode 格式/双向控制字符（Cf 等），与 Rust `normalize_model_note` 保持 1:1 一致：
// Cc(非空白): U+0000..U+0008, U+000E..U+001F, U+007F..U+0084, U+0086..U+009F
// Cf/格式符: U+00AD, U+061C, U+180E, U+200B..U+200F, U+202A..U+202E, U+2060..U+2064, U+2066..U+206F, U+FEFF, U+FFF9..U+FFFB
const STRIPPED_MODEL_NOTE_CHARS_RE =
  /[\u0000-\u0008\u000E-\u001F\u007F-\u0084\u0086-\u009F\u00AD\u061C\u180E\u200B-\u200F\u202A-\u202E\u2060-\u2064\u2066-\u206F\uFEFF\uFFF9-\uFFFB]/g;

const SMALL_PARAM_TOKEN_RE = /^(\d+(?:\.\d+)?)b$/;

function isSmallParamToken(token: string): boolean {
  const match = SMALL_PARAM_TOKEN_RE.exec(token);
  if (!match) {
    return false;
  }
  const value = Number(match[1]);
  return Number.isFinite(value) && value > 0 && value <= 8.0;
}

export const MODEL_ALIAS_MAX_CHARS = 32;

function normalizeSingleLineModelText(raw: unknown, maxChars: number): string | null {
  if (typeof raw !== "string") {
    return null;
  }
  const sanitized = raw.replace(STRIPPED_MODEL_NOTE_CHARS_RE, "");
  // 显式将 U+0085 (NEL) 按空白折叠，并在折叠后 trim，与 Rust `split_whitespace` 完全一致
  const collapsed = sanitized.replace(/[\s\u0085]+/g, " ").trim();
  if (!collapsed) {
    return null;
  }
  const truncated = Array.from(collapsed).slice(0, maxChars).join("").trim();
  return truncated || null;
}

export function normalizeModelNote(note: unknown): string | null {
  return normalizeSingleLineModelText(note, MODEL_NOTE_MAX_CHARS);
}

export function normalizeModelAlias(alias: unknown): string | null {
  return normalizeSingleLineModelText(alias, MODEL_ALIAS_MAX_CHARS);
}

export function inferModelTier(model: string): ProviderModelTier | null {
  const trimmed = model.trim().replace(/^\/+|\/+$/g, "");
  const segment = trimmed.split("/").pop()?.trim().toLowerCase() ?? "";
  if (!segment) {
    return null;
  }
  const tokens = segment.split(/[^a-z0-9]+/).filter(Boolean);
  const dotTokens = segment.split(/[^a-z0-9.]+/).filter(Boolean);
  const has = (needle: string) => tokens.includes(needle);
  const hasAny = (needles: string[]) => needles.some((n) => has(n));
  const hasFamily = (prefix: string) =>
    tokens.some(
      (t) =>
        t === prefix ||
        (t.startsWith(prefix) && t.length > prefix.length && /^[0-9]+$/.test(t.slice(prefix.length))),
    );
  const hasSmallParam = dotTokens.some(isSmallParamToken);
  const isGptFamilyToken = (t: string) => t === "gpt" || t === "chatgpt";
  const hasGptMajor = (major: string) =>
    tokens.some((t, idx) => {
      if (!isGptFamilyToken(t)) {
        return false;
      }
      const next = tokens[idx + 1];
      if (!next) {
        return false;
      }
      return (
        next === major ||
        (next.startsWith(major) && /^[a-z]/.test(next.slice(major.length)))
      );
    });

  const isLightCore =
    hasAny(["mini", "nano", "haiku", "lite", "small", "tiny", "instant", "air", "scout"]) ||
    hasSmallParam ||
    segment.includes("gpt-3.5") ||
    (hasFamily("qwen") && has("turbo"));
  const isReasoningFlag = hasAny(["r1", "reasoner", "thinking"]);

  if (isLightCore || (has("flash") && !isReasoningFlag)) {
    return "workhorse";
  }
  if (
    hasAny(["opus", "pro", "ultra", "max", "heavy", "large", "o1", "o3", "o4", "codex"]) ||
    isReasoningFlag ||
    hasGptMajor("5") ||
    segment.startsWith("gpt-5") ||
    segment.startsWith("chatgpt-5")
  ) {
    return "flagship";
  }
  if (
    hasAny(["sonnet", "plus", "coder", "chat", "medium", "gpt4", "gpt4o", "chatgpt4", "chatgpt4o"]) ||
    hasGptMajor("4") ||
    segment.startsWith("gpt-4") ||
    segment.startsWith("chatgpt-4") ||
    (tokens.some(isGptFamilyToken) && has("oss")) ||
    (hasFamily("deepseek") && hasAny(["v3", "v4", "v2"])) ||
    ["kimi", "glm", "doubao", "grok", "llama", "mistral", "qwen"].some((f) => hasFamily(f))
  ) {
    return "workhorse";
  }
  return null;
}

export function buildProviderModelConfig(
  identity: ProviderModelIdentity,
  declaration: ProviderModelCapabilityDeclaration,
  userPolicy: ProviderModelUserPolicy,
): ProviderModelConfig {
  // baseUrl 单点清洗：空白折叠为 null（= 继承），其余 trim 后透传。
  const rawBaseUrl = identity.baseUrl;
  const baseUrl =
    typeof rawBaseUrl === "string" ? rawBaseUrl.trim() || null : (rawBaseUrl ?? null);
  return {
    ...identity,
    protocol: identity.protocol ?? null,
    baseUrl,
    tier: normalizeModelTier(identity.tier),
    note: normalizeModelNote(identity.note),
    alias: normalizeModelAlias(identity.alias),
    ...declaration,
    ...userPolicy,
  };
}

function createEmptyModel(): ProviderModelConfig {
  return buildProviderModelConfig(
    {
      id: createId("model"),
      name: "",
      model: "",
      protocol: "openai-completions",
      baseUrl: null,
    },
    {
      capabilityPreset: "custom",
      capabilities: createDefaultCapabilities(),
    },
    createDefaultModelUserPolicy(),
  );
}

function createEmptyProvider(): ProviderConfig {
  const model = createEmptyModel();
  const name = "new-provider";
  const endpoints = getDefaultEndpoints();

  return {
    id: createId("provider"),
    name,
    protocol: "openai-completions",
    baseUrl: endpoints[0]?.baseUrl ?? defaultBaseUrlFor("openai-completions"),
    authType: "auto",
    supportedProtocols: ["openai-completions"],
    endpoints,
    apiKeyEnvVar: deriveEnvVarName(name),
    apiKeyValue: "",
    apiKeyPresent: false,
    models: [model],
    selectedModelId: model.id,
  };
}

function createPresetProvider(
  id: string,
  name: string,
  protocol: ProviderProtocol,
  baseUrl: string,
  modelName: string,
  modelIdValue: string,
): ProviderConfig {
  const modelId = createId("model");
  const endpoints = getDefaultEndpoints().map((item) =>
    item.protocol === protocol
      ? {
          ...item,
          enabled: true,
          baseUrl,
          authType: "auto" as ProviderAuthType,
        }
      : item,
  );

  return {
    id,
    name,
    protocol,
    baseUrl,
    authType: "auto",
    supportedProtocols: [protocol],
    endpoints,
    apiKeyEnvVar: deriveEnvVarName(name),
    apiKeyValue: "",
    apiKeyPresent: false,
    models: [
      buildProviderModelConfig(
        {
          id: modelId,
          name: modelName,
          model: modelIdValue,
          protocol,
        },
        resolveCapabilityDeclaration(
          protocol,
          modelIdValue,
          inferCapabilityPreset(protocol, modelIdValue),
          null,
        ),
        {
          ...createDefaultModelUserPolicy(),
          temperature: 0.2,
        },
      ),
    ],
    selectedModelId: modelId,
  };
}

function createDeepseekV4ProModel(): ProviderModelConfig {
  return buildProviderModelConfig(
    {
      id: createId("model"),
      name: "DeepSeek V4 Pro",
      model: "deepseek-v4-pro",
      protocol: "openai-completions",
    },
    resolveCapabilityDeclaration(
      "openai-completions",
      "deepseek-v4-pro",
      "deepseek-reasoner",
      null,
    ),
    {
      ...createDefaultModelUserPolicy(),
      temperature: 0.2,
      reasoningEffort: "medium",
    },
  );
}

function isDeepseekV4ProModelValue(modelValue: string) {
  const lower = modelValue.trim().toLowerCase();
  return lower === "deepseek-v4-pro" || lower.endsWith("/deepseek-v4-pro");
}

function modelUniquenessKey(modelValue: string) {
  if (isDeepseekV4ProModelValue(modelValue)) {
    return "deepseek-v4-pro";
  }
  return modelValue.trim().toLowerCase();
}

function dedupeModelsWithinProvider(
  models: ProviderModelConfig[],
  selectedModelId: string | null,
) {
  const seen = new Map<string, ProviderModelConfig>();
  let selectedReplacementId: string | null = null;
  const deduped = models.filter((model) => {
    const key = modelUniquenessKey(model.model);
    const existing = seen.get(key);
    if (!existing) {
      seen.set(key, model);
      return true;
    }
    if (model.id === selectedModelId) {
      selectedReplacementId = existing.id;
    }
    return false;
  });

  const nextSelectedModelId =
    selectedModelId && deduped.some((model) => model.id === selectedModelId)
      ? selectedModelId
      : selectedReplacementId ?? deduped[0]?.id ?? null;

  return {
    models: deduped,
    selectedModelId: nextSelectedModelId,
  };
}

function normalizeModel(
  provider: ProviderConfig,
  model: ProviderModelConfig,
): ProviderModelConfig {
  const protocol = getProviderProtocol(provider, model);
  const declaration = resolveModelCapabilityDeclaration(model, protocol);
  const userPolicy = resolveModelUserPolicy(model, declaration.capabilities);

  return buildProviderModelConfig(
    {
      id: model.id,
      name: model.name,
      model: model.model,
      protocol,
      baseUrl: model.baseUrl ?? null,
      tier: model.tier ?? null,
      note: model.note ?? null,
      alias: model.alias ?? null,
    },
    declaration,
    userPolicy,
  );
}

function normalizeProvider(provider: ProviderConfig): ProviderConfig {
  // D1 单点收敛：provider.protocol 先过 legacy 规范化，endpoints/supportedProtocols
  // 的映射在各自入口完成，models 在 normalizeModel 内收敛。
  const normalized: ProviderConfig = {
    ...provider,
    protocol: normalizeLegacyProtocol(provider.protocol),
  };
  const endpoints = normalizeEndpoints(normalized);
  const supportedProtocols = normalizeProtocolArray(
    normalized.supportedProtocols,
    endpoints,
    normalized.protocol,
  );
  const primaryProtocol = supportedProtocols[0] ?? normalized.protocol;
  const primaryEndpoint =
    endpoints.find((item) => item.protocol === primaryProtocol) ?? endpoints[0];

  const baseProvider: ProviderConfig = {
    ...normalized,
    protocol: primaryProtocol,
    baseUrl: primaryEndpoint?.baseUrl ?? defaultBaseUrlFor(primaryProtocol),
    authType: primaryEndpoint?.authType ?? "auto",
    supportedProtocols,
    endpoints,
  };

  let models = baseProvider.models.map((model) => normalizeModel(baseProvider, model));
  let selectedModelId = baseProvider.selectedModelId;
  if (baseProvider.id === "provider-deepseek") {
    if (!models.some((model) => isDeepseekV4ProModelValue(model.model))) {
      models.push(normalizeModel(baseProvider, createDeepseekV4ProModel()));
    }
  }
  ({ models, selectedModelId } = dedupeModelsWithinProvider(models, selectedModelId));

  return {
    ...baseProvider,
    apiKeyEnvVar: deriveEnvVarName(baseProvider.name),
    models,
    selectedModelId,
  };
}

function createBrowserRegistry(): ProviderRegistry {
  const ppx = createPresetProvider(
    "provider-ppx",
    "ppx",
    "openai-completions",
    "https://api.psydo.top/v1",
    "GPT 5.4",
    "gpt-5.4",
  );
  const openrouter = createPresetProvider(
    "provider-openrouter",
    "openrouter",
    "openai-completions",
    "https://openrouter.ai/api/v1",
    "OpenAI GPT-4.1 Mini",
    "openai/gpt-4.1-mini",
  );
  const deepseek = createPresetProvider(
    "provider-deepseek",
    "deepseek",
    "openai-completions",
    "https://api.deepseek.com/v1",
    "DeepSeek V4 Flash",
    "deepseek-v4-flash",
  );
  deepseek.models.push(createDeepseekV4ProModel());

  return {
    providers: [ppx, deepseek, openrouter].map(normalizeProvider),
    selectedProviderId: ppx.id,
  };
}

export type FetchModelCatalogInput = {
  providerId?: string | null;
  protocol: ProviderProtocol;
  /** 拉取用 Base URL：空/空白时按空串传给后端（后端按协议默认值解析）。 */
  baseUrl?: string | null;
  /** 表单中未保存的 API Key；缺省时由后端按 providerId 解析已存密钥。 */
  apiKey?: string | null;
};

export type AddModelsFromCatalogOptions = {
  protocol: ProviderProtocol;
  baseUrl?: string | null;
};

type ProviderState = {
  registry: ProviderRegistry | null;
  selectedReasoningEffort: ProviderReasoningEffort | null;
  loading: boolean;
  saving: boolean;
  error: string | null;
  notice: string | null;
  loadingModels: boolean;
  catalogError: string | null;
  catalogModels: string[];
  delegationPool: string[];
};

function delegationPoolAliases(
  providerId: string,
  model: Pick<ProviderModelConfig, "id" | "model">,
  providerName?: string,
): string[] {
  const pid = providerId.trim();
  const pname = providerName?.trim() ?? "";
  const mid = model.id.trim();
  const mval = model.model.trim();
  const aliases = new Set<string>();
  if (pid && mid) {
    aliases.add(`${pid}/${mid}`);
  }
  if (pid && mval) {
    aliases.add(`${pid}/${mval}`);
  }
  if (pname && mid) {
    aliases.add(`${pname}/${mid}`);
  }
  if (pname && mval) {
    aliases.add(`${pname}/${mval}`);
  }
  if (mid) {
    aliases.add(mid);
  }
  if (mval) {
    aliases.add(mval);
  }
  return Array.from(aliases);
}

function canonicalDelegationPoolSelector(
  providerId: string,
  model: Pick<ProviderModelConfig, "id" | "model">,
): string {
  const pid = providerId.trim();
  const mid = model.id.trim() || model.model.trim();
  if (!pid || mid.startsWith(`${pid}/`)) {
    return mid;
  }
  return `${pid}/${mid}`;
}

export const useProviderStore = defineStore("providers", {
  state: (): ProviderState => ({
    registry: null,
    selectedReasoningEffort: null,
    loading: false,
    saving: false,
    error: null,
    notice: null,
    loadingModels: false,
    catalogError: null,
    catalogModels: [],
    delegationPool: [],
  }),
  getters: {
    providers(state): ProviderConfig[] {
      return state.registry?.providers ?? [];
    },
    currentProvider(state): ProviderConfig | null {
      if (!state.registry) {
        return null;
      }

      const provider =
        state.registry.providers.find(
          (item) => item.id === state.registry?.selectedProviderId,
        ) ?? state.registry.providers[0];

      return provider ?? null;
    },
    currentModel(): ProviderModelConfig | null {
      if (!this.currentProvider) {
        return null;
      }

      return (
        this.currentProvider.models.find(
          (model) => model.id === this.currentProvider?.selectedModelId,
        ) ??
        this.currentProvider.models[0] ??
        null
      );
    },
    currentReasoningEffort(state): ProviderReasoningEffort | null {
      return state.selectedReasoningEffort;
    },
  },
  actions: {
    syncReasoningEffortFromCurrentModel() {
      const currentModel = this.currentModel;
      const supportsReasoning =
        currentModel?.capabilities?.supportsReasoning ?? false;
      this.selectedReasoningEffort = supportsReasoning
        ? (currentModel?.reasoningEffort ?? null)
        : null;
    },
    clearNotice() {
      this.notice = null;
    },
    async loadRegistry() {
      this.loading = true;
      this.error = null;

      try {
        if (!isTauriAvailable()) {
          this.registry = createBrowserRegistry();
          this.delegationPool = Array.isArray(this.registry.delegationPool)
            ? this.registry.delegationPool.filter(
                (item): item is string => typeof item === "string" && item.trim().length > 0,
              )
            : [];
          this.notice =
            "当前是浏览器预览模式，模型配置只用于界面预览，不会写入本地 providers.json。";
          return;
        }

        const registry = await safeInvoke<ProviderRegistry>(
          "load_provider_registry",
        );
        this.registry = {
          ...registry,
          providers: registry.providers.map(normalizeProvider),
        };
        this.delegationPool = Array.isArray(registry.delegationPool)
          ? registry.delegationPool.filter(
              (item): item is string => typeof item === "string" && item.trim().length > 0,
            )
          : [];
        this.syncReasoningEffortFromCurrentModel();
      } catch (error) {
        this.selectedReasoningEffort = null;
        this.error = `加载模型配置失败：${String(error)}`;
      } finally {
        this.loading = false;
      }
    },
    currentDelegationPool(): string[] {
      const raw =
        this.delegationPool.length > 0
          ? this.delegationPool
          : (this.registry?.delegationPool ?? []);
      return raw.filter((entry): entry is string => typeof entry === "string" && entry.trim().length > 0);
    },
    isInDelegationPool(
      providerId: string,
      model: Pick<ProviderModelConfig, "id" | "model">,
      providerName?: string,
    ): boolean {
      const aliases = delegationPoolAliases(providerId, model, providerName);
      return this.currentDelegationPool().some((entry) => aliases.includes(entry.trim()));
    },
    async toggleDelegationPool(
      providerId: string,
      model: Pick<ProviderModelConfig, "id" | "model">,
      providerName?: string,
    ): Promise<boolean> {
      const aliases = delegationPoolAliases(providerId, model, providerName);
      const currentPool = this.currentDelegationPool();
      const currentlyInPool = currentPool.some((entry) => aliases.includes(entry.trim()));
      const next = currentlyInPool
        ? currentPool.filter((entry) => !aliases.includes(entry.trim()))
        : [...currentPool, canonicalDelegationPoolSelector(providerId, model)];
      if (!isTauriAvailable()) {
        this.delegationPool = next;
        if (this.registry) {
          this.registry.delegationPool = next;
        }
        return !currentlyInPool;
      }
      const saved = await safeInvoke<ProviderRegistry>("save_delegation_pool", {
        models: next,
      });
      this.delegationPool = Array.isArray(saved?.delegationPool)
        ? saved.delegationPool.filter((item): item is string => typeof item === "string" && item.trim().length > 0)
        : [];
      if (this.registry) {
        this.registry.delegationPool = this.delegationPool;
      }
      return !currentlyInPool;
    },
    async saveRegistry(options: { silent?: boolean } = {}) {
      // 立即写盘：先取消窗口内待合并的调度，避免随后再写一次相同内容。
      if (registryPersistTimer !== null) {
        clearTimeout(registryPersistTimer);
        registryPersistTimer = null;
      }

      if (!this.registry) {
        return;
      }

      const silent = options.silent === true;

      this.registry.providers = this.registry.providers.map(normalizeProvider);

      if (!silent) {
        this.saving = true;
        this.error = null;
        this.notice = null;
      }

      try {
        if (!isTauriAvailable()) {
          if (!silent) {
            this.notice =
              "当前是浏览器预览模式，保存结果只保留在当前页面会话中。";
          }
          return;
        }

        const registry = await safeInvoke<ProviderRegistry>(
          "save_provider_registry",
          {
            registry: this.registry,
          },
        );
        this.registry = {
          ...registry,
          providers: registry.providers.map(normalizeProvider),
        };
        this.delegationPool = Array.isArray(registry.delegationPool)
          ? registry.delegationPool.filter(
              (item): item is string => typeof item === "string" && item.trim().length > 0,
            )
          : [];
        // 回写后的模型用户策略就是本次落盘的真相源：这里只兜底“当前模型不支持思考”，
        // 不能用模型默认值无条件覆盖用户刚选的强度，否则选择永远回落到默认。
        if (!this.currentModel?.capabilities?.supportsReasoning) {
          this.selectedReasoningEffort = null;
        }
        if (!silent) {
          this.notice = "提供商配置已保存；敏感密钥已写入应用密钥存储。";
        }
      } catch (error) {
        this.error = `保存模型配置失败：${String(error)}`;
      } finally {
        if (!silent) {
          this.saving = false;
        }
      }
    },
    /** 选择态变更后的合并落盘：同一窗口内多次变更只写一次 providers.json。 */
    scheduleRegistryPersist() {
      if (!this.registry || !isTauriAvailable()) {
        return;
      }

      if (registryPersistTimer !== null) {
        clearTimeout(registryPersistTimer);
      }

      registryPersistTimer = setTimeout(() => {
        registryPersistTimer = null;
        registryPersistChain = registryPersistChain
          .catch(() => undefined)
          .then(() => this.saveRegistry({ silent: true }))
          .then(
            () => undefined,
            () => undefined,
          );
      }, REGISTRY_PERSIST_DEBOUNCE_MS);
    },
    /** 立即收尾待合并的写盘（测试与退出前使用）。 */
    async flushRegistryPersist() {
      if (registryPersistTimer !== null) {
        clearTimeout(registryPersistTimer);
        registryPersistTimer = null;
        registryPersistChain = registryPersistChain
          .catch(() => undefined)
          .then(() => this.saveRegistry({ silent: true }))
          .then(
            () => undefined,
            () => undefined,
          );
      }

      await registryPersistChain.catch(() => undefined);
    },
    selectProvider(providerId: string) {
      if (!this.registry) {
        return;
      }

      this.registry.selectedProviderId = providerId;
      this.syncReasoningEffortFromCurrentModel();
      // 选择即偏好：调用方无需记得保存，窗口内合并写盘。
      this.scheduleRegistryPersist();
    },
    selectModel(providerId: string, modelId: string, sessionId?: string | null) {
      if (!this.registry) {
        return;
      }

      const provider = this.registry.providers.find(
        (item) => item.id === providerId,
      );
      if (!provider) {
        return;
      }

      provider.selectedModelId = modelId;
      this.registry.selectedProviderId = providerId;
      this.syncReasoningEffortFromCurrentModel();
      // 选择即偏好：调用方无需记得保存，窗口内合并写盘。
      this.scheduleRegistryPersist();
      // 契约 §1.1 / A6：落盘是用户级偏好（真源 providers.json）。会话级「已选未用」
      // 是**另一份**事实（进程内两态状态），必须同时写入下一跳才会真正切模型。
      // fail-soft：IPC 失败不回滚、不抛错——选择已落盘，重启后仍是新模型，
      // 丢的只是「本会话下一跳立即生效」。
      void publishSessionModelSelection({
        sessionId: sessionId?.trim() || activeSessionIdForModelSelection(),
        providerId,
        modelId,
        reasoningEffort: this.selectedReasoningEffort,
      });
    },
    setCurrentReasoningEffort(value: ProviderReasoningEffort | null) {
      const currentModel = this.currentModel;
      const nextValue = currentModel?.capabilities?.supportsReasoning
        ? normalizeReasoningEffort(value)
        : null;

      this.selectedReasoningEffort = nextValue;

      // 方案A：强度写回当前模型的用户策略（providers.json 是单点真相源），
      // 桌面端与 TUI 下次启动读到同一份选择，而不是只活在内存里。
      if (currentModel && currentModel.reasoningEffort !== nextValue) {
        currentModel.reasoningEffort = nextValue;
        this.scheduleRegistryPersist();
      }
    },
    addProvider() {
      if (!this.registry) {
        this.registry = {
          providers: [],
          selectedProviderId: null,
        };
      }

      const provider = createEmptyProvider();
      this.registry.providers.push(provider);
      this.registry.selectedProviderId = provider.id;
      return provider.id;
    },
    removeProvider(providerId: string) {
      if (!this.registry) {
        return;
      }

      this.registry.providers = this.registry.providers.filter(
        (item) => item.id !== providerId,
      );

      if (this.registry.selectedProviderId === providerId) {
        this.registry.selectedProviderId =
          this.registry.providers[0]?.id ?? null;
      }
    },
    updateProviderField<K extends keyof ProviderConfig>(
      providerId: string,
      key: K,
      value: ProviderConfig[K],
    ) {
      const provider = this.registry?.providers.find(
        (item) => item.id === providerId,
      );
      if (!provider) {
        return;
      }

      provider[key] = value;

      if (key === "name") {
        provider.apiKeyEnvVar = deriveEnvVarName(String(value));
      }
    },
    addModel(providerId: string) {
      const provider = this.registry?.providers.find(
        (item) => item.id === providerId,
      );
      if (!provider) {
        return;
      }

      const protocol = provider.supportedProtocols[0] ?? provider.protocol;
      const model = buildProviderModelConfig(
        {
          ...createEmptyModel(),
          id: createId("model"),
          protocol,
        },
        {
          capabilityPreset: "custom",
          capabilities: createDefaultCapabilities(),
        },
        createDefaultModelUserPolicy(),
      );
      provider.models.push(model);
      provider.selectedModelId = model.id;
    },
    upsertModel(providerId: string, payload: ProviderModelConfig) {
      const provider = this.registry?.providers.find(
        (item) => item.id === providerId,
      );
      if (!provider) {
        return null;
      }

      const normalizedPayload = normalizeModel(provider, payload);
      const duplicate = provider.models.find(
        (item) =>
          item.id !== normalizedPayload.id &&
          modelUniquenessKey(item.model) === modelUniquenessKey(normalizedPayload.model),
      );
      if (duplicate) {
        this.error = `同一提供商下已存在模型：${normalizedPayload.model}`;
        return null;
      }

      const index = provider.models.findIndex(
        (item) => item.id === normalizedPayload.id,
      );

      if (index >= 0) {
        provider.models[index] = normalizedPayload;
      } else {
        provider.models.push(normalizedPayload);
      }

      if (!provider.selectedModelId) {
        provider.selectedModelId = normalizedPayload.id;
      }
      this.error = null;
      return normalizedPayload;
    },
    updateModelField<K extends keyof ProviderModelConfig>(
      providerId: string,
      modelId: string,
      key: K,
      value: ProviderModelConfig[K],
    ) {
      const provider = this.registry?.providers.find(
        (item) => item.id === providerId,
      );
      const model = provider?.models.find((item) => item.id === modelId);

      if (!model) {
        return;
      }

      model[key] = value;
    },
    removeModel(providerId: string, modelId: string) {
      const provider = this.registry?.providers.find(
        (item) => item.id === providerId,
      );
      if (!provider) {
        return;
      }

      provider.models = provider.models.filter((item) => item.id !== modelId);

      if (provider.selectedModelId === modelId) {
        provider.selectedModelId = provider.models[0]?.id ?? null;
      }

      if (provider.models.length === 0) {
        const model = createEmptyModel();
        provider.models = [model];
        provider.selectedModelId = model.id;
      }
    },
    clearModelCatalog() {
      this.catalogModels = [];
      this.catalogError = null;
    },
    // D3/D6：模型目录拉取。浏览器预览模式由 isTauriAvailable 守卫直接提示、不触网；
    // Tauri 环境走 fetch_provider_models 命令，失败进 catalogError（不占用全局 error 横幅）。
    async fetchModelCatalog(input: FetchModelCatalogInput): Promise<string[]> {
      if (!isTauriAvailable()) {
        this.catalogModels = [];
        this.catalogError = null;
        this.notice = "预览模式不可用拉取模型列表；请在桌面应用内使用获取列表。";
        return [];
      }

      this.loadingModels = true;
      this.catalogError = null;
      try {
        const models = await safeInvoke<string[]>("fetch_provider_models", {
          providerId: input.providerId ?? null,
          protocol: input.protocol,
          baseUrl: input.baseUrl?.trim() || "",
          apiKey: input.apiKey?.trim() ? input.apiKey.trim() : null,
        });
        const list = Array.isArray(models)
          ? [...new Set(models.filter((item): item is string => typeof item === "string" && item.trim().length > 0).map((item) => item.trim()))]
          : [];
        this.catalogModels = list;
        return list;
      } catch (error) {
        this.catalogModels = [];
        this.catalogError = `拉取模型列表失败：${String(error)}`;
        return [];
      } finally {
        this.loadingModels = false;
      }
    },
    // D6：目录批量添加专用通道——预去重后批量 upsert，返回 {added, skipped}，
    // 不复用 upsertModel 的 this.error 错误通道（避免全局红色横幅误报）。
    addModelsFromCatalog(
      providerId: string,
      modelIds: string[],
      options: AddModelsFromCatalogOptions,
    ): { added: number; skipped: number; lastAddedModelId: string | null } {
      const provider = this.registry?.providers.find(
        (item) => item.id === providerId,
      );
      if (!provider) {
        return { added: 0, skipped: modelIds.length, lastAddedModelId: null };
      }

      const existingKeys = new Set(
        provider.models.map((model) => modelUniquenessKey(model.model)),
      );
      const batchKeys = new Set<string>();
      let added = 0;
      let skipped = 0;
      let lastAddedModelId: string | null = null;

      for (const rawId of modelIds) {
        const modelIdValue = String(rawId ?? "").trim();
        if (!modelIdValue) {
          skipped += 1;
          continue;
        }
        const key = modelUniquenessKey(modelIdValue);
        // 同 ID 按别名折叠：与既有模型冲突或批次内重复都计为跳过。
        if (existingKeys.has(key) || batchKeys.has(key)) {
          skipped += 1;
          continue;
        }

        batchKeys.add(key);
        const model = normalizeModel(
          provider,
          buildProviderModelConfig(
            {
              id: createId("model"),
              name: modelIdValue,
              model: modelIdValue,
              protocol: options.protocol,
              baseUrl: options.baseUrl ?? null,
            },
            {
              capabilityPreset: "custom",
              capabilities: createDefaultCapabilities(),
            },
            createDefaultModelUserPolicy(),
          ),
        );
        provider.models.push(model);
        existingKeys.add(key);
        added += 1;
        lastAddedModelId = model.id;
      }

      if (!provider.selectedModelId) {
        provider.selectedModelId =
          provider.models[provider.models.length - 1]?.id ?? null;
      }

      return { added, skipped, lastAddedModelId };
    },
  },
});

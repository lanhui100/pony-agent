import { createPinia, setActivePinia } from "pinia";
import parityFixture from "../../../tests/fixtures/smart-route-parity.json";
import { afterEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import {
  buildProviderModelConfig,
  createDefaultCapabilities,
  inferModelTier,
  MODEL_NOTE_MAX_CHARS,
  normalizeModelNote,
  normalizeModelTier,
  resolveCapabilityDeclaration,
  resolveModelUserPolicy,
  useProviderStore,
} from "../providers";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

const invokeMock = vi.mocked(invoke);

afterEach(() => {
  invokeMock.mockReset();
  if (typeof window !== "undefined") {
    delete window.__TAURI_INTERNALS__;
  }
});

describe("provider model tier normalization", () => {
  it("normalizes valid tiers (including legacy aliases) and degrades unknown values to null", () => {
    expect(normalizeModelTier("workhorse")).toBe("workhorse");
    expect(normalizeModelTier("flagship")).toBe("flagship");
    expect(normalizeModelTier("light")).toBe("workhorse");
    expect(normalizeModelTier("standard")).toBe("workhorse");
    expect(normalizeModelTier("advanced")).toBe("flagship");
    expect(normalizeModelTier("frontier")).toBeNull();
    expect(normalizeModelTier("  WORKHORSE  ")).toBe("workhorse");
    expect(normalizeModelTier(" Flagship ")).toBe("flagship");
    expect(normalizeModelTier("")).toBeNull();
    expect(normalizeModelTier(undefined)).toBeNull();
  });

  it("preserves model tier when building provider model config", () => {
    const caps = createDefaultCapabilities();
    const decl = resolveCapabilityDeclaration("openai-completions", "gpt-6.3-astra", "custom", caps);
    const policy = resolveModelUserPolicy(
      { temperature: 0, maxOutputTokens: 64000, reasoningEffort: null, reasoningBudgetTokens: null },
      caps,
    );
    const model = buildProviderModelConfig(
      {
        id: "model-adv",
        name: "Advanced Reasoning",
        model: "gpt-6.3-astra",
        tier: "flagship",
      },
      decl,
      policy,
    );
    expect(model.tier).toBe("flagship");

    const untiered = buildProviderModelConfig(
      {
        id: "model-raw",
        name: "Raw",
        model: "custom-raw",
      },
      decl,
      policy,
    );
    expect(untiered.tier).toBeNull();
  });
});

describe("delegation pool management", () => {
  it("toggles canonical provider/model entries and cleans up bare aliases on removal", async () => {
    setActivePinia(createPinia());
    const store = useProviderStore();

    const model = { id: "model-fast", model: "gpt-4.1-mini" };
    expect(store.isInDelegationPool("provider-openai", model)).toBe(false);

    const added = await store.toggleDelegationPool("provider-openai", model);
    expect(added).toBe(true);
    expect(store.delegationPool).toEqual(["provider-openai/model-fast"]);
    expect(store.isInDelegationPool("provider-openai", model)).toBe(true);

    // 兼容手写裸模型名或 model 字段，移出时一并清理
    store.delegationPool = ["gpt-4.1-mini", "provider-openai/model-fast"];
    const removed = await store.toggleDelegationPool("provider-openai", model);
    expect(removed).toBe(false);
    expect(store.delegationPool).toEqual([]);
    expect(store.isInDelegationPool("provider-openai", model)).toBe(false);
  });

  it("recognizes and removes legacy providerName/model aliases when providerName is passed", async () => {
    setActivePinia(createPinia());
    const store = useProviderStore();
    const model = { id: "model-id", model: "gpt-4.1-mini" };

    store.delegationPool = ["Provider One/model-id"];
    expect(store.isInDelegationPool("prov-id", model, "Provider One")).toBe(true);
    expect(store.isInDelegationPool("prov-id", model)).toBe(false);

    const removed = await store.toggleDelegationPool("prov-id", model, "Provider One");
    expect(removed).toBe(false);
    expect(store.delegationPool).toEqual([]);
    expect(store.isInDelegationPool("prov-id", model, "Provider One")).toBe(false);

    store.delegationPool = ["Provider One/gpt-4.1-mini", "other-provider/other-model"];
    expect(store.isInDelegationPool("prov-id", model, "Provider One")).toBe(true);
    const removedModelAlias = await store.toggleDelegationPool("prov-id", model, "Provider One");
    expect(removedModelAlias).toBe(false);
    expect(store.delegationPool).toEqual(["other-provider/other-model"]);
  });

  it("reads and persists camelCase delegationPool via Tauri IPC including omitted empty key and error rollback", async () => {
    (globalThis as unknown as { window: Record<string, unknown> }).window = {
      __TAURI_INTERNALS__: {},
    };
    setActivePinia(createPinia());
    const store = useProviderStore();
    const model = { id: "model-fast", model: "gpt-4.1-mini" };

    // 1. load_provider_registry 直接返回 providers.json 单一真源中的 delegationPool
    invokeMock.mockResolvedValueOnce({
      providers: [],
      selectedProviderId: "provider-openai",
      preferredModelIds: ["model-fast"],
      delegationPool: ["provider-openai/model-fast"],
    });
    await store.loadRegistry();
    expect(invokeMock).toHaveBeenCalledWith("load_provider_registry", undefined);
    expect(store.delegationPool).toEqual(["provider-openai/model-fast"]);
    expect(store.isInDelegationPool("provider-openai", model)).toBe(true);

    // 2. 移出最后一个元素时，Rust skip_serializing_if = "Vec::is_empty" 省略 delegationPool 键
    invokeMock.mockResolvedValueOnce({
      providers: [],
      selectedProviderId: "provider-openai",
      preferredModelIds: ["model-fast"],
    });
    const removed = await store.toggleDelegationPool("provider-openai", model);
    expect(removed).toBe(false);
    expect(invokeMock).toHaveBeenLastCalledWith("save_delegation_pool", {
      models: [],
    });
    expect(store.delegationPool).toEqual([]);

    // 3. IPC 失败时不得污染本地 delegationPool 状态
    invokeMock.mockRejectedValueOnce(new Error("disk full"));
    await expect(
      store.toggleDelegationPool("provider-openai", model),
    ).rejects.toThrow("disk full");
    expect(store.delegationPool).toEqual([]);
  });

  it("normalizes short model notes, strips control chars, and counts Unicode code points", () => {
    expect(normalizeModelNote("  前端样式强\n 响应快  ")).toBe("前端样式强 响应快");
    expect(normalizeModelNote("safe\u001b[31m\u0000\u0007text")).toBe("safe[31mtext");
    expect(normalizeModelNote("   ")).toBeNull();
    const longNote = "测".repeat(MODEL_NOTE_MAX_CHARS + 20);
    expect(Array.from(normalizeModelNote(longNote) ?? "").length).toBe(MODEL_NOTE_MAX_CHARS);
    // 代理对 emoji 按码点计数，60 个 🚀 不应被 UTF-16 长度误截为 30
    const emojiNote = "🚀".repeat(MODEL_NOTE_MAX_CHARS + 5);
    expect(Array.from(normalizeModelNote(emojiNote) ?? "").length).toBe(MODEL_NOTE_MAX_CHARS);
    // 截断落点若为空格，应自动修剪尾空格
    const trailingSpaceAtCut = `${"a".repeat(MODEL_NOTE_MAX_CHARS - 1)} b`;
    expect(normalizeModelNote(trailingSpaceAtCut)).toBe("a".repeat(MODEL_NOTE_MAX_CHARS - 1));
  });

  it("infers preset model tiers aligned with Rust infer_model_tier", () => {
    expect(inferModelTier("gpt-4.1-mini")).toBe("workhorse");
    expect(inferModelTier("openai/gpt-5-nano")).toBe("workhorse");
    expect(inferModelTier("claude-3-5-haiku")).toBe("workhorse");
    expect(inferModelTier("gemini-2.5-flash")).toBe("workhorse");
    expect(inferModelTier("gemini-2.5-flash-lite")).toBe("workhorse");
    expect(inferModelTier("o4-mini")).toBe("workhorse");
    expect(inferModelTier("qwen3-turbo")).toBe("workhorse");
    expect(inferModelTier("qwen2.5-turbo")).toBe("workhorse");
    expect(inferModelTier("qwen2.5-1.5b")).toBe("workhorse");
    expect(inferModelTier("qwen2.5-0.5b")).toBe("workhorse");

    expect(inferModelTier("claude-sonnet-4")).toBe("workhorse");
    expect(inferModelTier("gpt-4.1")).toBe("workhorse");
    expect(inferModelTier("deepseek-chat")).toBe("workhorse");
    expect(inferModelTier("qwen3-coder")).toBe("workhorse");
    expect(inferModelTier("qwen3-32b")).toBe("workhorse");
    expect(inferModelTier("qwen2.5-72b-instruct")).toBe("workhorse");
    expect(inferModelTier("llama3.1-70b")).toBe("workhorse");

    expect(inferModelTier("claude-opus-4-6")).toBe("flagship");
    expect(inferModelTier("gemini-2.5-pro")).toBe("flagship");
    expect(inferModelTier("gemini-2.5-flash-thinking")).toBe("flagship");
    expect(inferModelTier("deepseek-r1")).toBe("flagship");
    expect(inferModelTier("o3")).toBe("flagship");
    expect(inferModelTier("gpt-5.4")).toBe("flagship");
    expect(inferModelTier("openai:gpt-5")).toBe("flagship");
    expect(inferModelTier("deepseek/deepseek-r1:free")).toBe("flagship");
    expect(inferModelTier("google/gemini-2.5-flash:free")).toBe("workhorse");
    expect(inferModelTier("openai/gpt-4.1-mini:online")).toBe("workhorse");
    expect(inferModelTier("azure-gpt-5")).toBe("flagship");
    expect(inferModelTier("openai/gpt-5/")).toBe("flagship");
    expect(inferModelTier("deepseek-v4-pro")).toBe("flagship");

    expect(inferModelTier("custom-private-model")).toBeNull();
    expect(inferModelTier("   ")).toBeNull();
  });

  it("matches shared smart-route-parity.json fixture for tier and note", () => {
    const fixture = parityFixture as {
      tier: Array<{ model: string; expected: "workhorse" | "flagship" | null }>;
      tierParse: Array<{ input: string; expected: "workhorse" | "flagship" | null }>;
      note: Array<{ input: string; expected: string | null }>;
    };
    expect(fixture.tier.length).toBeGreaterThan(0);
    expect(fixture.note.length).toBeGreaterThan(0);

    for (const item of fixture.tier) {
      expect(inferModelTier(item.model), `tier mismatch for ${item.model}`).toBe(item.expected);
    }
    expect(fixture.tierParse.length).toBeGreaterThan(0);
    for (const item of fixture.tierParse) {
      expect(normalizeModelTier(item.input), `tierParse mismatch for ${item.input}`).toBe(item.expected);
    }
    for (const item of fixture.note) {
      expect(normalizeModelNote(item.input), `note mismatch for ${JSON.stringify(item.input)}`).toBe(
        item.expected,
      );
    }
  });
});

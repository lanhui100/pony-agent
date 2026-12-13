import { createPinia, setActivePinia } from "pinia";
import { afterEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import {
  buildProviderModelConfig,
  createDefaultCapabilities,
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
  it("normalizes valid tiers and degrades unknown values to null", () => {
    expect(normalizeModelTier("light")).toBe("light");
    expect(normalizeModelTier("standard")).toBe("standard");
    expect(normalizeModelTier("advanced")).toBe("advanced");
    expect(normalizeModelTier("frontier")).toBeNull();
    expect(normalizeModelTier("LIGHT")).toBeNull();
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
        tier: "advanced",
      },
      decl,
      policy,
    );
    expect(model.tier).toBe("advanced");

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
});

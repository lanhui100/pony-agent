// 会话级模型选择 · 桌面侧 IPC 断言（A5–A6）
//
// 契约真源：`.dev-team/contract-matrix-model-selection-l2-l3.md` §1.4 断言面（W-A）。
//
// # 这两条断言锁的是什么
//
// A5 锁「调用形态」：`selectModel` 落盘后必须真的把会话级选择推给后端
// `set_session_model_selection`——命令名、入参身份，以及 session_id 永远不得是空白。
// 空键会让所有未绑定会话共享同一桶状态，一次误写污染全局解析；Rust 侧对空 session_id
// 的拒绝（`Err`）不在本文件可测范围（`src-tauri/` 不在本测试写域），故这里锁的是
// store 侧的守卫：**不得把空白 session_id 发给后端**。
//
// A6 锁「fail-soft」：IPC **真的抛错**（不是返回 Err 字符串）时，`selectModel`
// 不得把异常冒到调用方，本地 `providers.json` 落盘仍必须完成。用户的选择已经落盘
// 就不会丢；会话级提示失败只意味着「下一跳不切模型」，不该让一次点击变成报错。
//
// # 会话 id 从哪来
//
// 生产实现从 `frontend-flight-recorder` 的 `activeSessionId` 读当前会话（`runtime`
// store 反向依赖本 store，不能反向 import）。故本测试用**真实**的
// `bindFrontendRecorderSession` 绑定会话，而不是 mock 任何 store——这样断言的正是
// 生产路径，而不是测试自造的桩。
//
// # 断言纪律
//
// AAA 结构；A6 的 mock 是真的 reject（不是成功路径的伪装）；等待 IPC 用
// `vi.waitFor` 显式条件轮询，不用裸 `sleep`。

import { createPinia, setActivePinia } from "pinia";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const invokeMock = vi.fn();

vi.mock("@/lib/tauri", () => ({
  isTauriAvailable: () => true,
  safeInvoke: (...args: unknown[]) => invokeMock(...args),
  invoke: (...args: unknown[]) => invokeMock(...args),
}));

import {
  bindFrontendRecorderSession,
  __resetFrontendFlightRecorderForTests,
} from "@/lib/frontend-flight-recorder";
import { useProviderStore } from "@/stores/providers";
import type { ProviderConfig, ProviderModelConfig } from "@/types/provider";

const SET_SESSION_MODEL_SELECTION = "set_session_model_selection";

/** jsdom 环境下 `process` 存在但无 Node 类型定义，这里按需取一个窄接口。 */
type UnhandledRejectionHook = (reason: unknown) => void;
type NodeProcessLike = {
  on: (event: "unhandledRejection", listener: UnhandledRejectionHook) => void;
  off: (event: "unhandledRejection", listener: UnhandledRejectionHook) => void;
};

function nodeProcess(): NodeProcessLike | undefined {
  return (globalThis as unknown as { process?: NodeProcessLike }).process;
}

/** 造一个最小模型配置（只填本断言面需要的字段）。 */
function modelConfig(id: string): ProviderModelConfig {
  return {
    id,
    name: id,
    model: id,
    protocol: null,
    baseUrl: null,
    tier: null,
    temperature: 0.2,
    maxOutputTokens: 1024,
    reasoningEffort: null,
    reasoningBudgetTokens: null,
    capabilityPreset: "custom",
    capabilities: {
      contextWindowTokens: 128000,
      supportsTools: true,
      supportsStreaming: true,
      supportsReasoning: false,
      supportsImageInput: false,
      supportsVideoInput: false,
      supportsAudioInput: false,
      supportsTextOutput: true,
      supportsImageOutput: false,
      supportsVideoOutput: false,
      supportsAudioOutput: false,
    },
  };
}

/** 造一个最小 provider（默认选中 `m-first`）。 */
function providerConfig(id: string): ProviderConfig {
  return {
    id,
    name: id,
    protocol: "openai-completions",
    baseUrl: `https://${id}.invalid/v1`,
    authType: "auto",
    supportedProtocols: ["openai-completions"],
    endpoints: [],
    apiKeyEnvVar: "P_WA_API_KEY",
    apiKeyValue: "",
    apiKeyPresent: false,
    models: [modelConfig("m-first"), modelConfig("m-second")],
    selectedModelId: "m-first",
  };
}

/**
 * 后端 `save_provider_registry` 的回显：**原样返回请求里的 registry**。
 *
 * 为什么不能造一份固定默认值的假 registry：store 落盘后会用它替换本地 state，
 * 回写一份默认 `m-first` 会把刚选中的 `m-second` 覆盖掉，让断言测的是夹具缺陷
 * 而不是被测行为。回显请求体是后端「写什么读什么」的真实语义。
 */
function echoSavedRegistry(payload?: Record<string, unknown>) {
  return payload?.registry ?? { providers: [], selectedProviderId: null };
}

beforeEach(() => {
  setActivePinia(createPinia());
  invokeMock.mockReset();
  __resetFrontendFlightRecorderForTests();
});

afterEach(() => {
  invokeMock.mockReset();
  __resetFrontendFlightRecorderForTests();
});

/** 装一个已加载 provider 的 store（绕过 loadRegistry，直接落内存态）。 */
function storeWithProvider(providerId: string) {
  const store = useProviderStore();
  store.registry = {
    providers: [providerConfig(providerId)],
    selectedProviderId: providerId,
  };
  return store;
}

/** 所有已发出的 `set_session_model_selection` 调用载荷。 */
function sessionSelectionPayloads(): Record<string, unknown>[] {
  return invokeMock.mock.calls
    .filter(([command]) => command === SET_SESSION_MODEL_SELECTION)
    .map(([, payload]) => (payload ?? {}) as Record<string, unknown>);
}

/** 是否已经发出过某条 IPC 命令。 */
function dispatched(command: string): boolean {
  return invokeMock.mock.calls.some(([name]) => name === command);
}

// ---------------------------------------------------------------------------
// A5：调用形态 + 空白 session_id 守卫
// ---------------------------------------------------------------------------

/**
 * A5：绑定会话后 `selectModel` 必须发出 `set_session_model_selection`，
 * 入参携带当前会话 id、provider / model，且与本次选择一致。
 *
 * 为什么断言「等于绑定的会话」而不是随便一个非空值：会话级 state 按 session_id
 * 分桶，身份错了就等于写进别人的桶——仲裁不了「这个会话该用哪个模型」。
 */
describe("A5 · set_session_model_selection 调用形态", () => {
  it("a5_select_model_dispatches_set_session_model_selection_for_bound_session", async () => {
    // Arrange
    const providerId = "p-a5";
    const store = storeWithProvider(providerId);
    invokeMock.mockImplementation(async (command: string, payload?: Record<string, unknown>) => {
      if (command === "save_provider_registry") {
        return echoSavedRegistry(payload);
      }
      return undefined;
    });

    // Act
    store.selectModel(providerId, "m-second", "sess-a5-ipc");
    await store.flushRegistryPersist();
    await vi.waitFor(() => {
      expect(
        dispatched(SET_SESSION_MODEL_SELECTION),
        "A5: 给了会话 id 后必须真的发出 set_session_model_selection",
      ).toBe(true);
    });

    // Assert：命令名逐字命中契约，且入参身份与本次选择一致
    const payloads = sessionSelectionPayloads();
    expect(payloads, "A5: set_session_model_selection 必须恰好被调用一次").toHaveLength(1);
    const payload = payloads[0];
    expect(payload.sessionId, "A5: session_id 必须是绑定的当前会话").toBe("sess-a5-ipc");
    expect(payload.providerId, "A5: 入参必须携带 providerId").toBe(providerId);
    expect(payload.modelId, "A5: 入参必须携带 modelId").toBe("m-second");
    // reasoningEffort 不断言「键必须存在」：省略与传 null 在 Tauri 侧同样折叠成 None，
    // 强制键存在会把正确实现判红。只锁「携带时必须与 store 的当前强度一致」。
    if (Object.prototype.hasOwnProperty.call(payload, "reasoningEffort")) {
      expect(
        payload.reasoningEffort,
        "A5: reasoningEffort 一旦携带，必须与 store 的当前思考强度一致",
      ).toBe(store.currentReasoningEffort);
    }

    // Assert：本地落盘同样完成（会话级 IPC 不能替代用户级偏好写入）
    expect(dispatched("save_provider_registry"), "A5: 本地 providers.json 落盘必须完成").toBe(
      true,
    );
  });

  /**
   * A5（空 session_id 守卫）：没有绑定会话时**不得**把空白 session_id 发给后端。
   *
   * 断言写法说明：不锁「不发」也不锁「必发」，只锁**载荷里的 session_id 永不为空白**
   * ——空白键是唯一的危险取值。两种正确实现（跳过 / 发非空键）都能通过，
   * 真正会出事的「发空键」被钉住。
   *
   * 同时断言本地选择与落盘不受影响：会话级旁路缺失不等于用户选择丢失。
   */
  it("a5_blank_session_id_is_never_sent_and_local_selection_survives", async () => {
    // Arrange：显式给空白会话 id，且 recorder 未绑定任何会话（两条来源都为空）
    const providerId = "p-a5-blank";
    const store = storeWithProvider(providerId);
    bindFrontendRecorderSession(null);
    invokeMock.mockImplementation(async (command: string, payload?: Record<string, unknown>) => {
      if (command === "save_provider_registry") {
        return echoSavedRegistry(payload);
      }
      return undefined;
    });

    // Act（不得抛出：调用方在 UI 事件里，抛出会打断点击链路）
    expect(() => store.selectModel(providerId, "m-second", "   ")).not.toThrow();
    await store.flushRegistryPersist();
    // 给 fire-and-forget 的旁路一个落定窗口（无论它选择跳过还是发出）。
    await new Promise((resolve) => setTimeout(resolve, 0));

    // Assert 1：任何已发出的调用都不带空白 session_id
    const blankSessions = sessionSelectionPayloads().filter(
      (payload) =>
        typeof payload.sessionId !== "string" || (payload.sessionId as string).trim().length === 0,
    );
    expect(
      blankSessions,
      `A5: 空白 session_id 绝不允许发给后端（会污染全局桶），实际 = ${JSON.stringify(blankSessions)}`,
    ).toEqual([]);

    // Assert 2：本地选择与落盘都不受影响
    const provider = store.registry?.providers.find((item) => item.id === providerId);
    expect(provider?.selectedModelId, "A5: 无会话绑定时本地选择仍必须生效").toBe("m-second");
    expect(
      dispatched("save_provider_registry"),
      "A5: 无会话绑定时本地落盘仍必须完成",
    ).toBe(true);
  });
});

// ---------------------------------------------------------------------------
// A6：IPC 抛错 ⇒ fail-soft，本地落盘仍完成
// ---------------------------------------------------------------------------

/**
 * A6：IPC **真的抛错**时 `selectModel` 不抛错、本地落盘仍完成。
 *
 * 三条断言缺一不可：
 * 1. 同步调用不抛（UI 点击链路不断）；
 * 2. 未捕获的 Promise 拒绝数为 0（`void promise.catch()` 漏写会让拒绝变成
 *    进程级 unhandled rejection，正是 fail-soft 最常见的破法）；
 * 3. 本地 `providers.json` 落盘仍完成，且用户选择未被清空。
 */
describe("A6 · selectModel 的 fail-soft", () => {
  it("a6_ipc_throw_does_not_escape_and_local_persist_still_completes", async () => {
    // Arrange：绑定会话 + 让会话级 IPC 真的抛错（不是返回 Err）
    const providerId = "p-a6";
    const store = storeWithProvider(providerId);
    invokeMock.mockImplementation(async (command: string, payload?: Record<string, unknown>) => {
      if (command === "save_provider_registry") {
        return echoSavedRegistry(payload);
      }
      if (command === SET_SESSION_MODEL_SELECTION) {
        throw new Error("ipc exploded: registry 未接线");
      }
      return undefined;
    });

    const unhandled: unknown[] = [];
    const hook: UnhandledRejectionHook = (reason) => unhandled.push(reason);
    const proc = nodeProcess();
    proc?.on("unhandledRejection", hook);

    try {
      // Act
      expect(() => store.selectModel(providerId, "m-second", "sess-a6")).not.toThrow();
      await store.flushRegistryPersist();
      await vi.waitFor(() => {
        expect(
          dispatched(SET_SESSION_MODEL_SELECTION),
          "A6: 前置——会话级 IPC 必须真的被调用过（否则测不到 fail-soft）",
        ).toBe(true);
      });
      // 让未处理拒绝在本轮事件循环内浮现（Node 在微任务队列清空后上报）。
      await new Promise((resolve) => setTimeout(resolve, 0));
    } finally {
      proc?.off("unhandledRejection", hook);
    }

    // Assert 1：没有未捕获的 Promise 拒绝
    expect(
      unhandled,
      `A6: IPC 抛错必须被就地吞掉，实际未捕获拒绝 = ${String(unhandled)}`,
    ).toEqual([]);

    // Assert 2：本地落盘仍完成
    expect(
      dispatched("save_provider_registry"),
      "A6: IPC 失败不得阻断本地 providers.json 落盘",
    ).toBe(true);

    // Assert 3：用户选择没有被清空
    const provider = store.registry?.providers.find((item) => item.id === providerId);
    expect(provider?.selectedModelId, "A6: fail-soft 不得清空用户选择").toBe("m-second");
  });
});

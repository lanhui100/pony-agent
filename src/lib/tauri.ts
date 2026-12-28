import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { addBreadcrumb, reportError, sanitizeString, shouldIgnoreTelemetryError } from "./telemetry";
import {
  isWebBackendAvailable,
  webInvoke,
  webListen,
  WebRpcError,
} from "./webTransport";

declare global {
  interface Window {
    __TAURI__?: unknown;
    __TAURI_INTERNALS__?: unknown;
  }
}

/**
 * 宿主在启动期注入的运行时上下文（ADR 2026-11-28-frontend-layering-and-design-system-convergence）。
 *
 * 为什么是回调注入而不是 `await import("@/stores/runtime")`：
 * 全部 store 都依赖本文件，本文件再反向 import store 就是环（`vite build` 报
 * `INEFFECTIVE_DYNAMIC_IMPORT`，且让 lib 层无法单独测试）。装配方向只允许
 * 「上层（main.ts / store）向 lib 注册能力」，lib 不知道 store 的存在。
 */
export type TauriRuntimeContext = {
  /** 当前活动 trace id（遥测关联用）；返回 undefined 表示无活动 trace。 */
  getActiveTraceId?: () => string | undefined;
};

let runtimeContext: TauriRuntimeContext = {};

/** 启动期注册运行时上下文（幂等覆盖；`main.ts` 在 pinia 装配后调用一次）。 */
export function configureTauriRuntimeContext(context: TauriRuntimeContext) {
  runtimeContext = context;
}

/** 是否运行在原生 Tauri 桌面容器内（窗口控制、原生弹窗、自动更新等桌面特性仅在此为 true 时启用）。 */
export function isNativeDesktop(): boolean {
  if (typeof window === "undefined") {
    return false;
  }

  return Boolean(window.__TAURI__ || window.__TAURI_INTERNALS__);
}

export { isWebBackendAvailable };

/** 是否存在可用后端（原生 Tauri 桌面 或 已连接的 `pony web` HTTP/SSE 服务）。 */
export function isBackendAvailable(): boolean {
  return isNativeDesktop() || isWebBackendAvailable();
}

/**
 * 历史兼容别名：当运行在原生 Tauri 桌面或已认证的 `pony web` 后端时返回 `true`。
 * 桌面专属特性（窗口控制、原生对话框、Updater）请使用 `isNativeDesktop()`。
 */
export function isTauriAvailable(): boolean {
  return isBackendAvailable();
}

const SENSITIVE_IPC_KEYS =
  /(^key$|token|secret|password|passwd|credential|authorization|api[_-]?key|service[_-]?key|private[_-]?key)/i;

const BINARY_IPC_KEYS = /(bytes[_-]?b64|base64|raw[_-]?bytes)/i;

const SENSITIVE_IPC_COMMANDS = new Set([
  "set_service_api_key",
  "save_provider_registry",
  "save_provider_registry_without_env_sync",
  "save_delegation_pool",
]);

const MAX_TELEMETRY_ARG_STRING_CHARS = 256;
const MAX_TELEMETRY_ARRAY_ITEMS = 16;

function truncateTelemetryString(value: string): string {
  const sanitized = sanitizeString(value);
  if (sanitized.length <= MAX_TELEMETRY_ARG_STRING_CHARS) {
    return sanitized;
  }
  return `${sanitized.slice(0, MAX_TELEMETRY_ARG_STRING_CHARS)}...[TRUNCATED:${sanitized.length} chars]`;
}

export function redactIpcArgs(obj: unknown, depth = 0): unknown {
  if (depth > 16) return "[MAX_DEPTH_EXCEEDED]";
  if (obj === null || obj === undefined) return obj;

  if (typeof obj === "string") {
    return truncateTelemetryString(obj);
  }

  if (typeof obj === "number" || typeof obj === "boolean") {
    return obj;
  }

  if (obj instanceof ArrayBuffer || ArrayBuffer.isView(obj)) {
    return `[PRUNED_BINARY: ${obj.byteLength} bytes]`;
  }

  if (Array.isArray(obj)) {
    if (obj.length > MAX_TELEMETRY_ARRAY_ITEMS) {
      return [
        ...obj.slice(0, MAX_TELEMETRY_ARRAY_ITEMS).map((item) => redactIpcArgs(item, depth + 1)),
        `[PRUNED_ARRAY: ${obj.length} items]`,
      ];
    }
    return obj.map((item) => redactIpcArgs(item, depth + 1));
  }

  if (typeof obj === "object") {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(obj as Record<string, unknown>)) {
      if (SENSITIVE_IPC_KEYS.test(k)) {
        out[k] = "[REDACTED]";
      } else if (BINARY_IPC_KEYS.test(k) && typeof v === "string") {
        out[k] = `[PRUNED_BINARY: ${v.length} chars]`;
      } else {
        out[k] = redactIpcArgs(v, depth + 1);
      }
    }
    return out;
  }

  return truncateTelemetryString(String(obj));
}

export function sanitizeIpcArgsForTelemetry(
  args?: Record<string, unknown>,
  command?: string,
): unknown {
  if (command && SENSITIVE_IPC_COMMANDS.has(command)) {
    return { redactedCommandArgs: true };
  }
  if (!args || typeof args !== "object") {
    return args;
  }

  const redacted = redactIpcArgs(args) as Record<string, unknown>;

  // 剪裁大型嵌套对象，如 input.history 和 input.images
  if (redacted.input && typeof redacted.input === "object") {
    const inputObj = { ...(redacted.input as Record<string, unknown>) };
    if (Array.isArray(inputObj.history)) {
      inputObj.history = `[PRUNED_HISTORY: ${inputObj.history.length} turns]`;
    }
    if (Array.isArray(inputObj.images)) {
      inputObj.images = `[PRUNED_IMAGES: ${inputObj.images.length} items]`;
    }
    redacted.input = inputObj;
  }

  return redacted;
}

/** 读宿主注入的活动 trace id；未注入或回调抛错 ⇒ undefined（遥测退化为无 trace）。 */
function readActiveTraceId(): string | undefined {
  try {
    return runtimeContext.getActiveTraceId?.();
  } catch {
    return undefined;
  }
}

export async function safeInvoke<T>(command: string, args?: Record<string, unknown>) {
  if (!isBackendAvailable()) {
    throw new Error("当前运行在浏览器预览模式，Tauri 后端不可用。");
  }

  const native = isNativeDesktop();
  if (command !== "ponysentry_capture") {
    addBreadcrumb("ipc", `safeInvoke:${command}`);
  }

  try {
    return native ? await invoke<T>(command, args) : await webInvoke<T>(command, args);
  } catch (err) {
    if (err instanceof WebRpcError && err.status === 401) {
      throw err;
    }
    if (command !== "ponysentry_capture") {
      const errStr = String(err);
      addBreadcrumb("ipc", `safeInvoke:${command} failed`, { error: errStr });

      // 诊断与测试桩错误直接静音，不生成 Sentry 垃圾 Issue
      if (shouldIgnoreTelemetryError(errStr)) {
        throw err;
      }

      const activeTraceId = readActiveTraceId();

      // 捕获 IPC 失败异常到 PonySentry (fire-and-forget)
      reportError({
        errorType: "IpcCommandError",
        message: `IPC command "${command}" failed: ${errStr}`,
        trace_id: activeTraceId,
        extra: {
          command,
          args: sanitizeIpcArgsForTelemetry(args, command) as Record<string, unknown>,
          error: errStr,
        },
        tags: {
          project: "pony-agent",
          source: native ? "tauri_safe_invoke" : "web_safe_invoke",
          command,
        },
      });
    }
    throw err;
  }
}

export async function safeListen<T>(
  event: string,
  handler: Parameters<typeof listen<T>>[1]
) {
  if (!isBackendAvailable()) {
    return () => {};
  }

  if (isNativeDesktop()) {
    return listen<T>(event, handler);
  }

  return webListen<T>(event, (evt) => {
    handler(evt as Parameters<Parameters<typeof listen<T>>[1]>[0]);
  });
}

/**
 * PonySentry 前端错误采集与上报模块 (Vue 3 + TypeScript)
 * 遵循 Sentry 最佳实践与零信任脱敏原则 (checklist A1-G3)
 */

import { isTauriAvailable, safeInvoke } from "./tauri";
import { isWebBackendAvailable } from "./webTransport";

function isNativeDesktopRuntime(): boolean {
  return isTauriAvailable() && !isWebBackendAvailable();
}

import packageJson from "../../package.json";

// wave-18 C5：默认零 egress —— ingest 端点与客户端凭证**仅**取自环境变量，
// 未配置即空串（禁止任何硬编码回落）。两者任一为空时 `reportError` 早退，不发 fetch。
//
// ⚠ 三处同源不变量（改一处必须同时改其余两处，否则发布版 issue 上报会被静默掐死）：
//   1. `.github/workflows/release.yml` 的 `VITE_PONYSENTRY_INGEST_URL` 缺省值（发布构建烧录）；
//   2. `src-tauri/tauri.conf.json` → `app.security.csp` 的 `connect-src` 白名单；
//   3. 本常量（消费端，浏览器/降级路径的直连 fetch，见下方 `fetch(${INGEST_URL}/api/v1/ingest)`）。
// 注：Tauri 宿主下首选走 IPC（`ponysentry_capture` → Rust 侧发网，不受 CSP 约束），
// CSP 只约束浏览器预览与 IPC 失败后的 fetch 降级路径；仍必须配置，否则该降级面直接失效。
// 注：本文件受 `tests/telemetry-credential.spec.ts` 族2 静态断言约束——**禁止**在此写出具体端点
// 字面量（含注释），端点真值只在 release.yml 与 tauri.conf.json 两处出现。
export const INGEST_URL =
  (import.meta.env?.VITE_PONYSENTRY_INGEST_URL as string) || "";
export const CLIENT_TOKEN =
  (import.meta.env?.VITE_PONYSENTRY_CLIENT_TOKEN as string) || "";
export const APP_RELEASE =
  (import.meta.env?.VITE_APP_RELEASE as string) || packageJson.version || "0.1.118";
export const APP_ENV =
  (import.meta.env?.VITE_APP_ENV as string) ||
  (import.meta.env?.DEV ? "dev" : "production");

// wave-18 C8：ingest 硬超时上限（非导出；对齐 NFR external_call_timeout_ms ≤ 3000ms）
const INGEST_TIMEOUT_MS = 3000;

export interface Frame {
  filename?: string;
  function?: string;
  lineno?: number;
  colno?: number;
  in_app?: boolean;
}

export interface Exception {
  error_type: string;
  value?: string;
  stacktrace?: Frame[];
}

export interface Breadcrumb {
  category: string;
  message: string;
  data?: Record<string, unknown>;
  timestamp?: number;
}

export interface IngestPayload {
  platform: string;
  release: string;
  environment: string;
  event_id?: string;
  trace_id?: string;
  message?: string;
  exception?: Exception;
  tags?: Record<string, string>;
  extra?: Record<string, unknown>;
  breadcrumbs?: Breadcrumb[];
}

export type BeforeSendCallback = (
  payload: IngestPayload
) => IngestPayload | null | Promise<IngestPayload | null>;

export const MAX_PAYLOAD_STRING_LENGTH = 2048;

export function truncateString(value: string, maxLength = MAX_PAYLOAD_STRING_LENGTH): string {
  if (typeof value !== "string") return value;
  if (value.length <= maxLength) return value;
  const suffix = "...[truncated]";
  const truncateAt = Math.max(0, maxLength - suffix.length);
  return value.slice(0, truncateAt) + suffix;
}

export function deepTruncate(obj: unknown, depth = 0): unknown {
  if (depth > 32) return "[MAX_DEPTH_EXCEEDED]";
  if (obj === null || obj === undefined) return obj;

  if (typeof obj === "string") {
    return truncateString(obj);
  }

  if (typeof obj === "number" || typeof obj === "boolean") {
    return obj;
  }

  if (Array.isArray(obj)) {
    return obj.map((item) => deepTruncate(item, depth + 1));
  }

  if (typeof obj === "object") {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(obj as Record<string, unknown>)) {
      out[k] = deepTruncate(v, depth + 1);
    }
    return out;
  }

  return obj;
}

/**
 * 默认 beforeSend 治理管道：
 * - 结合 isNetworkNoise 过滤网络连接中断、CORS、资源加载等噪音错误（返回 null 取消上报）；
 * - 对 extra / tags / breadcrumbs 做深度脱敏；
 * - 对长字符串字段进行截断（最大 2048 字符，加 ...[truncated] 后缀）。
 */
export const defaultBeforeSend: BeforeSendCallback = (payload: IngestPayload): IngestPayload | null => {
  if (payload.message && isNetworkNoise(payload.message)) {
    return null;
  }

  const sanitizedExtra = payload.extra ? (deepTruncate(deepSanitize(payload.extra)) as Record<string, unknown>) : undefined;
  const sanitizedTags = payload.tags ? (deepTruncate(deepSanitize(payload.tags)) as Record<string, string>) : undefined;
  const sanitizedBreadcrumbs = payload.breadcrumbs
    ? payload.breadcrumbs.map((b) => ({
        ...b,
        message: truncateString(sanitizeString(b.message)),
        data: b.data ? (deepTruncate(deepSanitize(b.data)) as Record<string, unknown>) : undefined,
      }))
    : undefined;

  return {
    ...payload,
    message: payload.message ? truncateString(sanitizeString(payload.message)) : payload.message,
    extra: sanitizedExtra,
    tags: sanitizedTags,
    breadcrumbs: sanitizedBreadcrumbs,
  };
};

let globalBeforeSend: BeforeSendCallback | null = defaultBeforeSend;

export function setBeforeSend(callback: BeforeSendCallback | null): void {
  globalBeforeSend = callback;
}

export function getBeforeSend(): BeforeSendCallback | null {
  return globalBeforeSend;
}

/**
 * 全局未捕获异常网络噪音清洗规则接口
 */
export interface NetworkNoiseRule {
  name: string;
  test: (message: string, url?: string) => boolean;
}

export const DEFAULT_NETWORK_NOISE_RULES: NetworkNoiseRule[] = [
  {
    name: "network_failed_fetch",
    test: (msg) => /Failed to fetch|NetworkError|Load failed|net::ERR_/i.test(msg),
  },
  {
    name: "cors_error",
    test: (msg) => /Cross-Origin Request Blocked|CORS request did not succeed/i.test(msg),
  },
  {
    name: "script_load_error",
    test: (msg) => /Loading chunk [\w-]+ failed|ChunkLoadError/i.test(msg),
  },
];

export function isNetworkNoise(message?: string, url?: string): boolean {
  if (!message) return false;
  return DEFAULT_NETWORK_NOISE_RULES.some((rule) => rule.test(message, url));
}

/**
 * W3C traceparent 获取与注入辅助契约
 */
export interface TraceParentContext {
  version: string;
  traceId: string;
  parentId: string;
  traceFlags: string;
}

export function parseTraceParent(header?: string | null): TraceParentContext | null {
  if (!header) return null;
  const match = /^([0-9a-f]{2})-([0-9a-f]{32})-([0-9a-f]{16})-([0-9a-f]{2})$/i.exec(header.trim());
  if (!match) return null;
  return {
    version: match[1],
    traceId: match[2],
    parentId: match[3],
    traceFlags: match[4],
  };
}

export function formatTraceParent(ctx: TraceParentContext): string {
  return `${ctx.version}-${ctx.traceId}-${ctx.parentId}-${ctx.traceFlags}`;
}

export function generateEventId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID().replace(/-/g, "");
  }
  return "xxxxxxxxxxxx4xxxyxxxxxxxxxxxxxxx".replace(/[xy]/g, (c) => {
    const r = (Math.random() * 16) | 0;
    const v = c === "x" ? r : (r & 0x3) | 0x8;
    return v.toString(16);
  });
}


// ---- 零信任脱敏规则 (客户端脱敏双保险) ----
const SENSITIVE_KEYS =
  /(^key$|token|password|passwd|secret|api[_-]?key|service[_-]?key|access[_-]?token|refresh[_-]?token|authorization|cookie|private[_-]?key|credential)/i;

export function sanitizeString(value: string): string {
  if (typeof value !== "string") return String(value);

  let s = value
    .replace(/\/home\/[^/\s"']+/g, "[USER_HOME]")
    .replace(/\/Users\/[^/\s"']+/g, "[USER_HOME]")
    .replace(
      /[A-Za-z]:\\(?:Users|Documents and Settings)\\[^\\\s"']+/g,
      "[USER_HOME]"
    );

  // Bearer / Basic token / 常见 api key 签名
  s = s.replace(
    /(bearer\s+[a-zA-Z0-9_.\-]{10,}|basic\s+[a-zA-Z0-9+/=]{10,})/gi,
    "[REDACTED_SECRET]"
  );
  s = s.replace(/(sk-[a-zA-Z0-9_-]{16,})/gi, "[REDACTED_SECRET]");
  s = s.replace(/([#?&](?:token|ticket)=)[^&\s#"']+/gi, "$1[REDACTED_SECRET]");

  return s;
}

export function deepSanitize(obj: unknown, depth = 0): unknown {
  if (depth > 32) return "[MAX_DEPTH_EXCEEDED]";
  if (obj === null || obj === undefined) return obj;

  if (typeof obj === "string") {
    return sanitizeString(obj);
  }

  if (typeof obj === "number" || typeof obj === "boolean") {
    return obj;
  }

  if (Array.isArray(obj)) {
    return obj.map((item) => deepSanitize(item, depth + 1));
  }

  if (typeof obj === "object") {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(obj as Record<string, unknown>)) {
      if (SENSITIVE_KEYS.test(k)) {
        out[k] = "[REDACTED_SECRET]";
      } else {
        out[k] = deepSanitize(v, depth + 1);
      }
    }
    return out;
  }

  return String(obj);
}

// ---- 面包屑队列 (上限 30 条环形缓冲，对齐 NFR PA-161 规范) ----
const MAX_BREADCRUMBS = 30;
const breadcrumbsQueue: Breadcrumb[] = [];

export function addBreadcrumb(
  category: string,
  message: string,
  data?: Record<string, unknown>
): void {
  const item: Breadcrumb = {
    category: truncateString(sanitizeString(category)),
    message: truncateString(sanitizeString(message)),
    timestamp: Date.now(),
  };

  if (data) {
    item.data = deepTruncate(deepSanitize(data)) as Record<string, unknown>;
  }

  breadcrumbsQueue.push(item);
  if (breadcrumbsQueue.length > MAX_BREADCRUMBS) {
    breadcrumbsQueue.shift();
  }
}

export function getBreadcrumbs(): Breadcrumb[] {
  return [...breadcrumbsQueue];
}

export function clearBreadcrumbs(): Breadcrumb[] {
  return breadcrumbsQueue.splice(0, breadcrumbsQueue.length);
}

// ---- 堆栈解析工具 ----
export function parseStackTrace(stack?: string): Frame[] {
  if (!stack || typeof stack !== "string") return [];

  const lines = stack.split("\n");
  const frames: Frame[] = [];

  for (const line of lines) {
    const trimmed = line.trim();
    if (!trimmed.startsWith("at ") && !trimmed.includes("@")) continue;

    // Chrome/V8: at functionName (filename:line:col) or at filename:line:col
    const v8Match = trimmed.match(/^at\s+(?:(.+?)\s+\((.+?):(\d+):(\d+)\)|(.+?):(\d+):(\d+))$/);
    if (v8Match) {
      const fn = v8Match[1] || undefined;
      const file = v8Match[2] || v8Match[5];
      const lineno = parseInt(v8Match[3] || v8Match[6], 10);
      const colno = parseInt(v8Match[4] || v8Match[7], 10);

      frames.push({
        filename: sanitizeString(file || ""),
        function: fn ? sanitizeString(fn) : undefined,
        lineno: isNaN(lineno) ? undefined : lineno,
        colno: isNaN(colno) ? undefined : colno,
        in_app: !file?.includes("node_modules"),
      });
      continue;
    }

    // Firefox/Safari: fn@filename:line:col
    const ffMatch = trimmed.match(/^(?:(.*?)@)?(.*?):(\d+):(\d+)$/);
    if (ffMatch) {
      const fn = ffMatch[1] || undefined;
      const file = ffMatch[2];
      const lineno = parseInt(ffMatch[3], 10);
      const colno = parseInt(ffMatch[4], 10);

      frames.push({
        filename: sanitizeString(file || ""),
        function: fn ? sanitizeString(fn) : undefined,
        lineno: isNaN(lineno) ? undefined : lineno,
        colno: isNaN(colno) ? undefined : colno,
        in_app: !file?.includes("node_modules"),
      });
    }
  }

  return frames;
}

export interface ReportErrorOptions {
  errorType?: string;
  message: string;
  stack?: string;
  frames?: Frame[];
  tags?: Record<string, string>;
  extra?: Record<string, unknown>;
  platform?: string;
  trace_id?: string;
}

export function buildIngestPayload(options: ReportErrorOptions): IngestPayload {
  const errorType = options.errorType || "Error";
  const rawMessage = options.message || "Unknown error";
  const sanitizedMsg = sanitizeString(rawMessage);

  const stacktrace =
    options.frames ||
    (options.stack ? parseStackTrace(options.stack) : undefined);

  const mergedTags: Record<string, string> = {
    project: "pony-agent",
    ...(options.tags ? (deepSanitize(options.tags) as Record<string, string>) : {}),
  };

  return {
    platform:
      options.platform ||
      (isNativeDesktopRuntime() ? "tauri" : isWebBackendAvailable() ? "web" : "vue"),
    release: APP_RELEASE,
    environment: APP_ENV,
    event_id: generateEventId(),
    trace_id: options.trace_id,
    message: sanitizedMsg,
    exception: {
      error_type: sanitizeString(errorType),
      value: sanitizedMsg,
      stacktrace,
    },
    tags: mergedTags,
    extra: options.extra
      ? (deepSanitize(options.extra) as Record<string, unknown>)
      : undefined,
    breadcrumbs: clearBreadcrumbs(),
  };
}

export function shouldIgnoreTelemetryError(message?: string): boolean {
  if (!message || typeof message !== "string") return false;
  // 忽略用于离线自测、E2E 诊断以及探针预埋的诊断桩错误，避免污染生产监控
  if (message.includes("DIAG_STUB") || message.includes("DIAG:")) {
    return true;
  }
  // 忽略 Ask 控制请求的重放、过期、已知陈旧版本 CAS 竞争等良性控制流错误
  if (
    message.includes("cannot be consumed: replay, expiry, cross-session, or version/nonce mismatch") ||
    message.includes("stale mutation rejected") ||
    message.includes("unknown control request") ||
    message.includes("control request") && message.includes("kind mismatch")
  ) {
    return true;
  }
  return false;
}

/**
 * 核心上报方法 (Fire-and-Forget，永不阻塞或抛出异常)
 */
export async function reportError(options: ReportErrorOptions): Promise<void> {
  // 过滤内部/E2E诊断探针桩错误
  if (shouldIgnoreTelemetryError(options.message)) {
    return;
  }

  // 结合 isNetworkNoise 过滤网络连接中断、CORS、资源加载等噪音错误
  if (isNetworkNoise(options.message)) {
    return;
  }

  // 自动化测试环境严格静音，防止测试模拟异常污染生产/预发 Sentry 监控 (ADR 0028)
  if (
    Boolean((globalThis as { process?: { env?: Record<string, string> } }).process?.env?.VITEST)
  ) {
    return;
  }

  try {
    let payload: IngestPayload | null = buildIngestPayload(options);

    // beforeSend 管道装配：支持异步或同步 beforeSend。
    // 若返回 null，立即取消上报；若抛出异常，捕获并降级打印警告，保留原 payload 继续上报。
    if (globalBeforeSend) {
      try {
        const result = await globalBeforeSend(payload);
        if (result === null) {
          return;
        }
        if (result) {
          payload = result;
        }
      } catch (hookErr) {
        console.warn("[ponysentry] beforeSend hook execution error:", hookErr);
      }
    }

    // 1. 若处于桌面端环境，优先通过 Tauri IPC 委托给 core 客户端上报
    if (isNativeDesktopRuntime()) {
      try {
        await safeInvoke("ponysentry_capture", { payload });
        return;
      } catch (ipcErr) {
        // 如果 IPC 上报失败，降级到直接 fetch
        console.warn("[ponysentry] IPC capture fallback to fetch:", ipcErr);
      }
    }

    // 2. 浏览器环境或 IPC 降级：直接 HTTP POST 到 Ingest
    //    wave-18 C5：ingest 端点 / client token 未配置（空串）时零 egress ——
    //    不发起 fetch，也不携带 X-Client-Token 头。
    if (!INGEST_URL || !CLIENT_TOKEN) {
      return;
    }
    const headers: Record<string, string> = {
      "Content-Type": "application/json",
    };
    if (CLIENT_TOKEN) {
      headers["X-Client-Token"] = CLIENT_TOKEN;
    }

    // wave-18 C8：ingest 硬超时 ≤ 3000ms（对齐 NFR external_call_timeout_ms）。
    // 按 Lead 指定使用 AbortController + setTimeout（不使用其静态 timeout 便捷方法：旧 WebView 兼容风险）。
    const controller = new AbortController();
    const timeoutId = setTimeout(() => controller.abort(), INGEST_TIMEOUT_MS);
    fetch(`${INGEST_URL}/api/v1/ingest`, {
      method: "POST",
      headers,
      body: JSON.stringify(payload),
      keepalive: true,
      signal: controller.signal,
    })
      .catch((fetchErr) => {
        // 含超时触发的 AbortError：静默吸收，保持 fire-and-forget 语义
        console.warn("[ponysentry] fetch ingest silent fail:", fetchErr);
      })
      .finally(() => clearTimeout(timeoutId));
  } catch (err) {
    // 捕获所有潜在异常，保证遥测永远不影响前端运行
    console.warn("[ponysentry] reportError internal silent error:", err);
  }
}

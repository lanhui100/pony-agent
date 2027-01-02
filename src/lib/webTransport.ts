/**
 * `pony web` 浏览器端传输与认证桥接层（ADR: lib 层严禁依赖 `@/stores` 或 `@tauri-apps/*`）。
 *
 * 职责：
 * - 启动期提取 `#token=<launch_token>` 并立即通过 `history.replaceState` 从地址栏/历史记录中抹除；
 * - 调用 `POST /v1/auth/exchange`：纯 HTTP 下将 `sessionToken` 仅保存在 JS 内存（零 localStorage/sessionStorage）；
 *   HTTPS 下使用服务端下发的 `__Host-pony_session` HttpOnly Cookie；
 * - 提供 `webInvoke(command, args)` 映射到 `POST /v1/rpc/:command`；
 * - 提供 `webListen(event, handler)` 通过 `POST /v1/auth/sse-ticket` + `EventSource` 订阅事件，
 *   断线时立即关闭旧连接并按指数退避换取全新一次性票据重连。
 */

export type WebAuthMode = "memory_token" | "cookie";
export type WebAuthStatus = "unknown" | "authenticated" | "unauthenticated" | "unavailable";

export interface WebAuthState {
  status: WebAuthStatus;
  mode: WebAuthMode | null;
  expiresAtMs: number | null;
  lastError: string | null;
}

export interface WebTransportConfig {
  getActiveSessionId?: () => string | undefined;
  baseUrl?: string;
}

export interface WebEvent<T> {
  event: string;
  id: number;
  payload: T;
}

export class WebRpcError extends Error {
  readonly status: number;
  readonly code: string;
  readonly command: string;

  constructor(message: string, opts: { status: number; code: string; command: string }) {
    super(message);
    this.name = "WebRpcError";
    this.status = opts.status;
    this.code = opts.code;
    this.command = opts.command;
  }
}

type AuthListener = (state: WebAuthState) => void;
type GenericEventHandler = (evt: WebEvent<unknown>) => void;

let config: WebTransportConfig = {};
let sessionToken: string | null = null;
let webBackendEnabled = false;
let authState: WebAuthState = {
  status: "unknown",
  mode: null,
  expiresAtMs: null,
  lastError: null,
};

const authListeners = new Set<AuthListener>();
const eventListeners = new Map<string, Set<GenericEventHandler>>();
const attachedEventTypes = new Set<string>();

let activeEventSource: EventSource | null = null;
let activeSseSessionId: string | null = null;
let connectingSseSessionId: string | null = null;
let sseReconnectTimer: ReturnType<typeof setTimeout> | null = null;
let sseReconnectAttempt = 0;
let sseConnecting = false;
let sseConnectionGen = 0;
let nextEventId = 1;

function baseUrl(): string {
  return (config.baseUrl ?? "").replace(/\/+$/, "");
}

function emitAuthState(): void {
  const snapshot = getWebAuthState();
  for (const listener of authListeners) {
    try {
      listener(snapshot);
    } catch {
      // 单个监听者异常不得阻断其余订阅者
    }
  }
}

function setAuthState(next: WebAuthState): void {
  authState = next;
  emitAuthState();
}

function buildAuthHeaders(extra?: Record<string, string>): Record<string, string> {
  const headers: Record<string, string> = { ...(extra ?? {}) };
  if (authState.mode === "memory_token" && sessionToken) {
    headers.Authorization = `Bearer ${sessionToken}`;
  }
  return headers;
}

function isRunningInTauri(): boolean {
  if (typeof window === "undefined") return false;
  const w = window as unknown as { __TAURI__?: unknown; __TAURI_INTERNALS__?: unknown };
  return Boolean(w.__TAURI__ || w.__TAURI_INTERNALS__);
}

export function configureWebTransport(next: WebTransportConfig): void {
  config = { ...config, ...next };
}

export function getWebAuthState(): WebAuthState {
  return { ...authState };
}

export function subscribeWebAuthState(listener: AuthListener): () => void {
  authListeners.add(listener);
  return () => {
    authListeners.delete(listener);
  };
}

export function isWebBackendAvailable(): boolean {
  if (typeof window === "undefined" || isRunningInTauri()) {
    return false;
  }
  return webBackendEnabled || authState.status === "authenticated";
}

/** 仅用于测试重置内部单例状态。 */
export function __resetWebTransportForTests(): void {
  closeSseConnection();
  config = {};
  sessionToken = null;
  webBackendEnabled = false;
  authState = { status: "unknown", mode: null, expiresAtMs: null, lastError: null };
  authListeners.clear();
  eventListeners.clear();
  attachedEventTypes.clear();
  sseReconnectAttempt = 0;
  sseConnecting = false;
  sseConnectionGen = 0;
  nextEventId = 1;
}

/**
 * 从 `window.location.hash` 提取 `#token=...`，并立即用 `history.replaceState` 抹除，
 * 防止 Launch Token 滞留在地址栏、浏览器历史或截图中。
 */
export function extractAndScrubLaunchTokenFromHash(): string | null {
  if (typeof window === "undefined") return null;
  const rawHash = window.location.hash;
  if (!rawHash || rawHash.length <= 1) return null;

  const params = new URLSearchParams(rawHash.slice(1));
  const token = params.get("token")?.trim() ?? "";
  if (!token) return null;

  params.delete("token");
  const rest = params.toString();
  const cleanUrl = `${window.location.pathname}${window.location.search}${rest ? `#${rest}` : ""}`;
  try {
    window.history.replaceState(null, "", cleanUrl);
  } catch {
    // 某些受限环境可能禁止 replaceState，降级忽略
  }
  return token;
}

/** 用 Launch Token 向 `POST /v1/auth/exchange` 换取内存 Session Token 或 HTTPS Cookie。 */
export async function exchangeLaunchToken(token: string): Promise<WebAuthState> {
  const trimmed = token.trim();
  if (!trimmed) {
    const err = new WebRpcError("launch token is required", {
      status: 400,
      code: "missing_token",
      command: "auth/exchange",
    });
    setAuthState({
      status: "unauthenticated",
      mode: null,
      expiresAtMs: null,
      lastError: err.message,
    });
    throw err;
  }

  const resp = await fetch(`${baseUrl()}/v1/auth/exchange`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    credentials: "same-origin",
    body: JSON.stringify({ token: trimmed }),
  });

  const payload = await safeReadJson(resp);
  if (!resp.ok) {
    const message = extractErrorMessage(payload, `Auth exchange failed (${resp.status})`);
    const code = extractErrorCode(payload, "unauthorized");
    sessionToken = null;
    setAuthState({
      status: "unauthenticated",
      mode: null,
      expiresAtMs: null,
      lastError: message,
    });
    throw new WebRpcError(message, { status: resp.status, code, command: "auth/exchange" });
  }

  const data = (payload ?? {}) as {
    mode?: string;
    sessionToken?: string;
    expiresInSecs?: number;
  };
  const mode: WebAuthMode = data.mode === "cookie" ? "cookie" : "memory_token";
  sessionToken = mode === "memory_token" && typeof data.sessionToken === "string"
    ? data.sessionToken
    : null;
  const expiresAtMs =
    typeof data.expiresInSecs === "number" && data.expiresInSecs > 0
      ? Date.now() + data.expiresInSecs * 1000
      : null;

  webBackendEnabled = true;
  setAuthState({
    status: "authenticated",
    mode,
    expiresAtMs,
    lastError: null,
  });
  if (eventListeners.size > 0 && !activeEventSource && !sseConnecting) {
    void openSseConnection(resolveCurrentSessionId());
  }
  return getWebAuthState();
}

/** 浏览器启动期自动引导认证：优先消费 `#token=`，否则探测已有 HTTPS Cookie 会话。 */
export async function bootstrapWebAuth(): Promise<WebAuthState> {
  if (typeof window === "undefined" || isRunningInTauri()) {
    return getWebAuthState();
  }

  const hashToken = extractAndScrubLaunchTokenFromHash();
  if (hashToken) {
    try {
      return await exchangeLaunchToken(hashToken);
    } catch {
      return getWebAuthState();
    }
  }

  if (authState.status === "authenticated" && authState.mode === "memory_token" && sessionToken !== null) {
    return getWebAuthState();
  }

  try {
    const probe = await fetch(`${baseUrl()}/v1/sessions`, {
      method: "GET",
      credentials: "same-origin",
    });
    if (probe.ok) {
      webBackendEnabled = true;
      setAuthState({
        status: "authenticated",
        mode: "cookie",
        expiresAtMs: null,
        lastError: null,
      });
      if (eventListeners.size > 0 && !activeEventSource && !sseConnecting) {
        void openSseConnection(resolveCurrentSessionId());
      }
      return getWebAuthState();
    }
    if (probe.status === 401) {
      webBackendEnabled = true;
      setAuthState({
        status: "unauthenticated",
        mode: null,
        expiresAtMs: null,
        lastError: null,
      });
      return getWebAuthState();
    }
    setAuthState({
      status: "unavailable",
      mode: null,
      expiresAtMs: null,
      lastError: `Unexpected probe status: ${probe.status}`,
    });
    return getWebAuthState();
  } catch (err) {
    setAuthState({
      status: "unavailable",
      mode: null,
      expiresAtMs: null,
      lastError: err instanceof Error ? err.message : String(err),
    });
    return getWebAuthState();
  }
}

/** 主动登出并吊销当前浏览器会话。 */
export async function logoutWebSession(): Promise<void> {
  try {
    await fetch(`${baseUrl()}/v1/auth/logout`, {
      method: "POST",
      headers: buildAuthHeaders({ "Content-Type": "application/json" }),
      credentials: "same-origin",
      body: "{}",
    });
  } catch {
    // 登出网络失败仍须本地清态
  } finally {
    sessionToken = null;
    closeSseConnection();
    setAuthState({
      status: "unauthenticated",
      mode: null,
      expiresAtMs: null,
      lastError: null,
    });
  }
}

async function handleUnauthorizedResponse(resp: Response, command: string): Promise<never> {
  const payload = await safeReadJson(resp);
  const msg = extractErrorMessage(payload, "Session expired or unauthorized");
  sessionToken = null;
  closeSseConnection();
  setAuthState({
    status: "unauthenticated",
    mode: null,
    expiresAtMs: null,
    lastError: msg,
  });
  throw new WebRpcError(msg, { status: 401, code: "unauthorized", command });
}

/** 通过已鉴权的 HTTP 请求调用后端 REST JSON 接口（自动附加 Cookie / Bearer 与 401 失效处理）。 */
export async function webFetchJson<T>(path: string, init?: RequestInit): Promise<T> {
  const normalizedPath = path.startsWith("/") ? path : `/${path}`;
  const url = `${baseUrl()}${normalizedPath}`;
  const method = (init?.method ?? "GET").toUpperCase();

  const callerHeaders: Record<string, string> = {};
  if (init?.headers) {
    new Headers(init.headers).forEach((v, k) => {
      callerHeaders[k] = v;
    });
  }
  if (
    init?.body !== undefined &&
    !Object.keys(callerHeaders).some((k) => k.toLowerCase() === "content-type")
  ) {
    callerHeaders["Content-Type"] = "application/json";
  }

  const resp = await fetch(url, {
    ...init,
    method,
    headers: buildAuthHeaders(callerHeaders),
    credentials: "same-origin",
  });

  if (resp.status === 401) {
    await handleUnauthorizedResponse(resp, normalizedPath);
  }

  if (!resp.ok) {
    const payload = await safeReadJson(resp);
    const msg = extractErrorMessage(
      payload,
      `HTTP ${method} "${normalizedPath}" failed (${resp.status})`,
    );
    const code = extractErrorCode(payload, "http_error");
    throw new WebRpcError(msg, { status: resp.status, code, command: normalizedPath });
  }

  if (resp.status === 204) {
    return undefined as T;
  }

  return (await safeReadJson(resp)) as T;
}

/** 通过 `POST /v1/rpc/:command` 调用后端命令。 */
export async function webInvoke<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  const url = `${baseUrl()}/v1/rpc/${encodeURIComponent(command)}`;
  const resp = await fetch(url, {
    method: "POST",
    headers: buildAuthHeaders({ "Content-Type": "application/json" }),
    credentials: "same-origin",
    body: JSON.stringify(args ?? {}),
  });

  if (resp.status === 401) {
    await handleUnauthorizedResponse(resp, command);
  }

  if (!resp.ok) {
    const payload = await safeReadJson(resp);
    const msg = extractErrorMessage(payload, `RPC "${command}" failed (${resp.status})`);
    const code = extractErrorCode(payload, "rpc_error");
    throw new WebRpcError(msg, { status: resp.status, code, command });
  }

  if (resp.status === 204) {
    return undefined as T;
  }

  const data = await safeReadJson(resp);
  if (
    data &&
    typeof data === "object" &&
    "ok" in data &&
    (data as Record<string, unknown>).ok === true &&
    "result" in data
  ) {
    return (data as { result: T }).result;
  }
  return data as T;
}

/** 订阅后端 SSE 事件流并按 Tauri `Event<T>` 形态分发。 */
export async function webListen<T>(
  event: string,
  handler: (evt: WebEvent<T>) => void,
): Promise<() => void> {
  let set = eventListeners.get(event);
  if (!set) {
    set = new Set();
    eventListeners.set(event, set);
  }
  const wrapped = handler as GenericEventHandler;
  set.add(wrapped);

  if (activeEventSource && !attachedEventTypes.has(event)) {
    attachNamedSseListener(activeEventSource, event);
  } else if (!activeEventSource && !sseConnecting && authState.status === "authenticated") {
    const sid = resolveCurrentSessionId();
    void openSseConnection(sid);
  }

  return () => {
    const current = eventListeners.get(event);
    if (current) {
      current.delete(wrapped);
      if (current.size === 0) {
        eventListeners.delete(event);
      }
    }
    if (eventListeners.size === 0) {
      closeSseConnection();
    }
  };
}

/** 切换活动会话时重建 SSE 票据连接。 */
export function reconnectWebEvents(sessionId: string): void {
  const trimmed = sessionId.trim();
  if (!trimmed || eventListeners.size === 0) return;
  if (
    (activeSseSessionId === trimmed && activeEventSource) ||
    connectingSseSessionId === trimmed
  ) {
    return;
  }
  closeSseConnection();
  void openSseConnection(trimmed);
}

function resolveCurrentSessionId(): string {
  try {
    const sid = config.getActiveSessionId?.()?.trim();
    if (sid) return sid;
  } catch {
    // 忽略回调异常
  }
  return "default";
}

function closeSseConnection(): void {
  sseConnectionGen += 1;
  if (sseReconnectTimer !== null) {
    clearTimeout(sseReconnectTimer);
    sseReconnectTimer = null;
  }
  if (activeEventSource) {
    activeEventSource.close();
    activeEventSource = null;
  }
  activeSseSessionId = null;
  connectingSseSessionId = null;
  attachedEventTypes.clear();
  sseConnecting = false;
}

async function openSseConnection(sessionId: string): Promise<void> {
  if (sseConnecting || eventListeners.size === 0 || authState.status !== "authenticated") return;
  if (typeof EventSource === "undefined") return;
  const gen = ++sseConnectionGen;
  sseConnecting = true;
  connectingSseSessionId = sessionId;

  try {
    const ticketResp = await fetch(`${baseUrl()}/v1/auth/sse-ticket`, {
      method: "POST",
      headers: buildAuthHeaders({ "Content-Type": "application/json" }),
      credentials: "same-origin",
      body: JSON.stringify({ sessionId }),
    });

    if (gen !== sseConnectionGen || authState.status !== "authenticated" || eventListeners.size === 0) return;
    if (ticketResp.status === 401) {
      sessionToken = null;
      closeSseConnection();
      setAuthState({
        status: "unauthenticated",
        mode: null,
        expiresAtMs: null,
        lastError: "SSE authentication expired",
      });
      return;
    }

    if (!ticketResp.ok) {
      sseConnecting = false;
      scheduleSseReconnect(sessionId);
      return;
    }

    const ticketBody = (await safeReadJson(ticketResp)) as { ticket?: string } | null;
    const ticket = ticketBody?.ticket?.trim();
    if (!ticket) {
      sseConnecting = false;
      scheduleSseReconnect(sessionId);
      return;
    }

    if (gen !== sseConnectionGen || authState.status !== "authenticated" || eventListeners.size === 0) {
      return;
    }

    const sseUrl = `${baseUrl()}/v1/sessions/${encodeURIComponent(sessionId)}/events?ticket=${encodeURIComponent(ticket)}`;
    const es = new EventSource(sseUrl, { withCredentials: true });
    activeEventSource = es;
    activeSseSessionId = sessionId;
    attachedEventTypes.clear();

    es.onopen = () => {
      sseReconnectAttempt = 0;
    };

    es.onmessage = (msg) => {
      dispatchRawMessage(msg.data);
    };

    for (const eventName of eventListeners.keys()) {
      attachNamedSseListener(es, eventName);
    }
    attachNamedSseListener(es, "stream:shutdown");

    es.onerror = () => {
      // 严禁复用已失效的单次票据自动重连：立即关闭并退避申请新票据
      const wasActive = activeEventSource === es;
      if (wasActive) {
        activeEventSource = null;
        activeSseSessionId = null;
        attachedEventTypes.clear();
      }
      es.close();
      if (wasActive && eventListeners.size > 0 && authState.status === "authenticated") {
        scheduleSseReconnect(resolveCurrentSessionId());
      }
    };
  } catch {
    if (gen === sseConnectionGen && authState.status === "authenticated") {
      scheduleSseReconnect(sessionId);
    }
  } finally {
    if (gen === sseConnectionGen) {
      sseConnecting = false;
      connectingSseSessionId = null;
    }
  }
}

function attachNamedSseListener(es: EventSource, eventName: string): void {
  if (attachedEventTypes.has(eventName)) return;
  attachedEventTypes.add(eventName);
  es.addEventListener(eventName, (raw) => {
    const data = (raw as MessageEvent).data;
    const payload = parseSsePayload(data);
    dispatchToEventHandlers(eventName, payload);
    if (eventName === "stream:shutdown" && activeEventSource === es) {
      activeEventSource = null;
      activeSseSessionId = null;
      attachedEventTypes.clear();
      es.close();
      if (eventListeners.size > 0 && authState.status === "authenticated") {
        scheduleSseReconnect(resolveCurrentSessionId(), 3_000);
      }
    }
  });
}

function dispatchRawMessage(rawData: unknown): void {
  const parsed = parseSsePayload(rawData);
  if (parsed && typeof parsed === "object" && "event" in parsed) {
    const envelope = parsed as { event?: unknown; payload?: unknown };
    if (typeof envelope.event === "string") {
      dispatchToEventHandlers(envelope.event, envelope.payload ?? parsed);
    }
  }
}

function dispatchToEventHandlers(eventName: string, payload: unknown): void {
  const handlers = eventListeners.get(eventName);
  if (!handlers || handlers.size === 0) return;
  const evt: WebEvent<unknown> = { event: eventName, id: nextEventId++, payload };
  for (const handler of handlers) {
    try {
      handler(evt);
    } catch {
      // 单个事件处理器异常不影响其余订阅者
    }
  }
}

function scheduleSseReconnect(sessionId: string, minDelayMs = 0): void {
  if (sseReconnectTimer !== null || eventListeners.size === 0) return;
  const delayMs = Math.max(minDelayMs, Math.min(15_000, 500 * Math.pow(2, sseReconnectAttempt)));
  sseReconnectAttempt += 1;
  sseReconnectTimer = setTimeout(() => {
    sseReconnectTimer = null;
    if (eventListeners.size > 0 && authState.status === "authenticated") {
      void openSseConnection(sessionId);
    }
  }, delayMs);
}

function parseSsePayload(raw: unknown): unknown {
  if (typeof raw !== "string") return raw;
  try {
    return JSON.parse(raw);
  } catch {
    return raw;
  }
}

async function safeReadJson(resp: Response): Promise<unknown> {
  try {
    const text = await resp.text();
    return text ? JSON.parse(text) : null;
  } catch {
    return null;
  }
}

function extractErrorMessage(payload: unknown, fallback: string): string {
  if (payload && typeof payload === "object") {
    const obj = payload as { error?: { message?: unknown }; message?: unknown };
    if (typeof obj.error?.message === "string" && obj.error.message.trim()) {
      return obj.error.message;
    }
    if (typeof obj.message === "string" && obj.message.trim()) {
      return obj.message;
    }
  }
  return fallback;
}

function extractErrorCode(payload: unknown, fallback: string): string {
  if (payload && typeof payload === "object") {
    const obj = payload as { error?: { code?: unknown }; code?: unknown };
    if (typeof obj.error?.code === "string" && obj.error.code.trim()) {
      return obj.error.code;
    }
    if (typeof obj.code === "string" && obj.code.trim()) {
      return obj.code;
    }
  }
  return fallback;
}

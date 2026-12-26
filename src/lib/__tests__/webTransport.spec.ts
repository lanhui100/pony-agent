import { sanitizeString } from "../telemetry";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  __resetWebTransportForTests,
  bootstrapWebAuth,
  configureWebTransport,
  exchangeLaunchToken,
  extractAndScrubLaunchTokenFromHash,
  getWebAuthState,
  isWebBackendAvailable,
  logoutWebSession,
  subscribeWebAuthState,
  webFetchJson,
  webInvoke,
  webListen,
  WebRpcError,
} from "../webTransport";
import { isBackendAvailable, isNativeDesktop, safeInvoke, safeListen } from "../tauri";

class FakeEventSource {
  static instances: FakeEventSource[] = [];
  url: string;
  withCredentials: boolean;
  closed = false;
  onopen: ((ev: Event) => void) | null = null;
  onmessage: ((ev: MessageEvent) => void) | null = null;
  onerror: ((ev: Event) => void) | null = null;
  listeners = new Map<string, Set<(ev: Event) => void>>();

  constructor(url: string, init?: { withCredentials?: boolean }) {
    this.url = url;
    this.withCredentials = Boolean(init?.withCredentials);
    FakeEventSource.instances.push(this);
  }

  addEventListener(type: string, fn: (ev: Event) => void) {
    let set = this.listeners.get(type);
    if (!set) {
      set = new Set();
      this.listeners.set(type, set);
    }
    set.add(fn);
  }

  close() {
    this.closed = true;
  }

  emitOpen() {
    this.onopen?.(new Event("open"));
  }

  emitError() {
    this.onerror?.(new Event("error"));
  }

  emitNamed(type: string, data: unknown) {
    const set = this.listeners.get(type);
    if (!set) return;
    const ev = new MessageEvent(type, {
      data: typeof data === "string" ? data : JSON.stringify(data),
    });
    for (const fn of set) fn(ev);
  }
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(body === undefined ? null : JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("webTransport", () => {
  beforeEach(() => {
    __resetWebTransportForTests();
    FakeEventSource.instances = [];
    vi.stubGlobal("EventSource", FakeEventSource);
    window.history.replaceState(null, "", "/");
    delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  it("extracts #token= from hash and scrubs it immediately via history.replaceState", () => {
    window.history.replaceState(null, "", "/chat?tab=1#foo=bar&token=secret123");
    const token = extractAndScrubLaunchTokenFromHash();
    expect(token).toBe("secret123");
    expect(window.location.hash).toBe("#foo=bar");
    expect(window.location.search).toBe("?tab=1");
  });

  it("exchanges launch token in memory_token mode without touching web storage", async () => {
    const fetchMock = vi.fn().mockResolvedValueOnce(
      jsonResponse({ mode: "memory_token", sessionToken: "sess-tok-1", expiresInSecs: 3600 }),
    );
    vi.stubGlobal("fetch", fetchMock);

    const state = await exchangeLaunchToken("launch-tok");
    expect(state.status).toBe("authenticated");
    expect(state.mode).toBe("memory_token");
    expect(isWebBackendAvailable()).toBe(true);
    expect(isBackendAvailable()).toBe(true);
    expect(isNativeDesktop()).toBe(false);
    expect(window.localStorage.length).toBe(0);

    fetchMock.mockResolvedValueOnce(jsonResponse([{ conversationId: "s1" }]));
    const sessions = await safeInvoke<unknown[]>("list_sessions", {});
    expect(sessions).toEqual([{ conversationId: "s1" }]);

    const [rpcUrl, rpcInit] = fetchMock.mock.calls[1] as [string, RequestInit];
    expect(rpcUrl).toBe("/v1/rpc/list_sessions");
    expect((rpcInit.headers as Record<string, string>).Authorization).toBe("Bearer sess-tok-1");
    expect(rpcInit.credentials).toBe("same-origin");
  });

  it("exchanges launch token in HTTPS cookie mode without Authorization Bearer header", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse({ mode: "cookie", expiresInSecs: 3600 }))
      .mockResolvedValueOnce(jsonResponse({ platform: "web" }));
    vi.stubGlobal("fetch", fetchMock);

    const state = await exchangeLaunchToken("launch-tok");
    expect(state.mode).toBe("cookie");

    await webInvoke("get_platform");
    const [, rpcInit] = fetchMock.mock.calls[1] as [string, RequestInit];
    expect((rpcInit.headers as Record<string, string>).Authorization).toBeUndefined();
    expect(rpcInit.credentials).toBe("same-origin");
  });

  it("transitions to unauthenticated and notifies listeners on 401 RPC", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        jsonResponse({ mode: "memory_token", sessionToken: "tok", expiresInSecs: 60 }),
      )
      .mockResolvedValueOnce(
        jsonResponse({ error: { code: "unauthorized", message: "expired" } }, 401),
      );
    vi.stubGlobal("fetch", fetchMock);

    await exchangeLaunchToken("launch-tok");
    const statuses: string[] = [];
    const unsub = subscribeWebAuthState((s) => statuses.push(s.status));

    await expect(webInvoke("list_sessions")).rejects.toBeInstanceOf(WebRpcError);
    expect(getWebAuthState().status).toBe("unauthenticated");
    expect(statuses).toContain("unauthenticated");
    unsub();
  });

  it("bootstraps via probe when no hash token is present", async () => {
    const fetchMock = vi.fn().mockResolvedValueOnce(jsonResponse({ error: "unauth" }, 401));
    vi.stubGlobal("fetch", fetchMock);

    const state = await bootstrapWebAuth();
    expect(state.status).toBe("unauthenticated");
  });

  it("subscribes to SSE with single-use ticket and reconnects with a fresh ticket on error", async () => {
    vi.useFakeTimers();
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        jsonResponse({ mode: "memory_token", sessionToken: "sess-tok", expiresInSecs: 3600 }),
      )
      .mockResolvedValueOnce(jsonResponse({ ticket: "ticket-1", expiresInSecs: 30 }))
      .mockResolvedValueOnce(jsonResponse({ ticket: "ticket-2", expiresInSecs: 30 }));
    vi.stubGlobal("fetch", fetchMock);

    configureWebTransport({ getActiveSessionId: () => "sess-42" });
    await exchangeLaunchToken("launch-tok");

    const received: unknown[] = [];
    const unlisten = await safeListen<{ delta: string }>("turn:delta", (evt) => {
      received.push(evt.payload);
    });

    await vi.waitFor(() => {
      expect(FakeEventSource.instances.length).toBe(1);
    });

    const es1 = FakeEventSource.instances[0];
    expect(es1.url).toBe("/v1/sessions/sess-42/events?ticket=ticket-1");
    expect(es1.withCredentials).toBe(true);
    es1.emitOpen();
    es1.emitNamed("turn:delta", { delta: "hello" });
    expect(received).toEqual([{ delta: "hello" }]);

    // Error must close es1 immediately and request a brand-new ticket after backoff
    es1.emitError();
    expect(es1.closed).toBe(true);

    await vi.advanceTimersByTimeAsync(500);
    await vi.waitFor(() => {
      expect(FakeEventSource.instances.length).toBe(2);
    });
    expect(FakeEventSource.instances[1].url).toBe("/v1/sessions/sess-42/events?ticket=ticket-2");

    unlisten();
    expect(FakeEventSource.instances[1].closed).toBe(true);
  });

  it("logs out cleanly and clears auth state", async () => {
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(
        jsonResponse({ mode: "memory_token", sessionToken: "tok", expiresInSecs: 60 }),
      )
      .mockResolvedValueOnce(jsonResponse({ revoked: true }));
    vi.stubGlobal("fetch", fetchMock);

    await exchangeLaunchToken("launch-tok");
    await logoutWebSession();
    expect(getWebAuthState().status).toBe("unauthenticated");
  });
});

describe("telemetry URL secret redaction", () => {
  it("redacts #token= and ?ticket=/&ticket= from strings", () => {
    expect(
      sanitizeString("https://127.0.0.1:8787/#token=secret_launch_123")
    ).toBe("https://127.0.0.1:8787/#token=[REDACTED_SECRET]");
    expect(
      sanitizeString("GET /v1/sessions/s1/events?ticket=sse_tkt_abc&foo=1")
    ).toBe("GET /v1/sessions/s1/events?ticket=[REDACTED_SECRET]&foo=1");
  });
});

describe("webFetchJson & stream:shutdown", () => {
  beforeEach(() => {
    __resetWebTransportForTests();
    configureWebTransport({ baseUrl: "" });
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("webFetchJson sends Bearer header and flips authState to unauthenticated on 401", async () => {
    const fetchMock = vi.fn().mockImplementation(async (url: string) => {
      if (url === "/v1/auth/exchange") {
        return new Response(
          JSON.stringify({ mode: "memory_token", sessionToken: "tok_m3", expires_in_secs: 600 }),
          { status: 200, headers: { "Content-Type": "application/json" } }
        );
      }
      return new Response(
        JSON.stringify({ error: { code: "unauthorized", message: "expired" } }),
        { status: 401, headers: { "Content-Type": "application/json" } }
      );
    });
    vi.stubGlobal("fetch", fetchMock);

    await exchangeLaunchToken("launch_m3_12345");
    await expect(webFetchJson("/v1/fs/list")).rejects.toThrow("expired");
    expect(getWebAuthState().status).toBe("unauthenticated");
  });

  it("handles stream:shutdown by closing EventSource and scheduling >=3000ms reconnect without crashing", async () => {
    vi.useFakeTimers();
    try {
      const created: FakeEventSource[] = [];
      class TrackingES extends FakeEventSource {
        constructor(url: string, init?: { withCredentials?: boolean }) {
          super(url, init);
          created.push(this);
        }
      }
      vi.stubGlobal("EventSource", TrackingES);

      let ticketCount = 0;
      const fetchMock = vi.fn().mockImplementation(async (url: string) => {
        if (url === "/v1/auth/exchange") {
          return new Response(
            JSON.stringify({ mode: "memory_token", sessionToken: "tok_sd", expiresInSecs: 600 }),
            { status: 200, headers: { "Content-Type": "application/json" } }
          );
        }
        if (url === "/v1/auth/sse-ticket") {
          ticketCount += 1;
          return new Response(
            JSON.stringify({ ticket: `tkt_${ticketCount}`, expiresInSecs: 30 }),
            { status: 200, headers: { "Content-Type": "application/json" } }
          );
        }
        return new Response("{}", { status: 200 });
      });
      vi.stubGlobal("fetch", fetchMock);

      await exchangeLaunchToken("launch_sd_12345");
      const unsub = await webListen("turn:delta", () => {});
      await vi.advanceTimersByTimeAsync(0);
      expect(created).toHaveLength(1);
      const es1 = created[0];
      expect(es1.closed).toBe(false);

      // Emit stream:shutdown without any explicit listener registered for it
      es1.emitNamed("stream:shutdown", { reason: "server_shutdown" });
      expect(es1.closed).toBe(true);

      // Should NOT reconnect before 3000ms
      await vi.advanceTimersByTimeAsync(2_900);
      expect(created).toHaveLength(1);

      // Reconnects at >=3000ms with a fresh single-use ticket
      await vi.advanceTimersByTimeAsync(200);
      expect(created).toHaveLength(2);
      expect(ticketCount).toBe(2);

      unsub();
    } finally {
      vi.useRealTimers();
    }
  });
});

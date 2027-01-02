import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import orchestrationSource from "@/stores/runtime/orchestration.ts?raw";
import { useCopyFeedback } from "@/composables/useTraceProjection";
import {
  __resetWebTransportForTests,
  configureWebTransport,
  exchangeLaunchToken,
  reconnectWebEvents,
  webListen,
} from "@/lib/webTransport";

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

describe("webDesktopParity", () => {
  const originalClipboardDescriptor = Object.getOwnPropertyDescriptor(
    navigator,
    "clipboard"
  );

  beforeEach(() => {
    __resetWebTransportForTests();
    FakeEventSource.instances = [];
    vi.stubGlobal("EventSource", FakeEventSource);
    window.history.replaceState(null, "", "/");
    delete (window as unknown as { __TAURI__?: unknown }).__TAURI__;
    delete (window as unknown as { __TAURI_INTERNALS__?: unknown }).__TAURI_INTERNALS__;
  });

  afterEach(() => {
    if (originalClipboardDescriptor) {
      Object.defineProperty(navigator, "clipboard", originalClipboardDescriptor);
    } else {
      Reflect.deleteProperty(navigator as unknown as Record<string, unknown>, "clipboard");
    }
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
  });

  it("useCopyFeedback does not throw when navigator.clipboard is undefined", () => {
    Object.defineProperty(navigator, "clipboard", {
      value: undefined,
      configurable: true,
    });

    const feedback = useCopyFeedback();
    expect(() => feedback.copyText("session-id", "sess-abc-123")).not.toThrow();
    feedback.dispose();
  });

  it("reconnectWebEvents closes previous EventSource and binds new ticket+EventSource to newSessionId without duplicate listeners", async () => {
    const requestedSessionIds: string[] = [];
    let ticketSeq = 0;

    const fetchMock = vi.fn().mockImplementation(async (url: string, init?: RequestInit) => {
      if (url === "/v1/auth/exchange") {
        return jsonResponse({
          mode: "memory_token",
          sessionToken: "sess-tok-parity",
          expiresInSecs: 3600,
        });
      }
      if (url === "/v1/auth/sse-ticket") {
        const parsed = JSON.parse(String(init?.body ?? "{}")) as { sessionId?: string };
        requestedSessionIds.push(parsed.sessionId ?? "");
        ticketSeq += 1;
        return jsonResponse({ ticket: `ticket-${ticketSeq}`, expiresInSecs: 30 });
      }
      return jsonResponse({});
    });
    vi.stubGlobal("fetch", fetchMock);

    configureWebTransport({ getActiveSessionId: () => "session-old" });
    await exchangeLaunchToken("launch-tok-parity");

    const received: unknown[] = [];
    const unlisten = await webListen<{ seq: number }>("turn:delta", (evt) => {
      received.push(evt.payload);
    });

    await vi.waitFor(() => {
      expect(FakeEventSource.instances).toHaveLength(1);
    });

    const es1 = FakeEventSource.instances[0];
    expect(es1.url).toBe("/v1/sessions/session-old/events?ticket=ticket-1");
    expect(es1.closed).toBe(false);

    reconnectWebEvents("session-new");

    await vi.waitFor(() => {
      expect(FakeEventSource.instances).toHaveLength(2);
    });

    const es2 = FakeEventSource.instances[1];
    expect(es1.closed).toBe(true);
    expect(es2.closed).toBe(false);
    expect(es2.url).toBe("/v1/sessions/session-new/events?ticket=ticket-2");
    expect(requestedSessionIds).toEqual(["session-old", "session-new"]);

    es2.emitNamed("turn:delta", { seq: 1 });
    expect(received).toEqual([{ seq: 1 }]);

    unlisten();
    expect(es2.closed).toBe(true);
  });

  it("orchestration.ts invokes reconnectWebEvents when switching or activating sessions", () => {
    expect(orchestrationSource).toMatch(/reconnectWebEvents\s*\(/);
  });
});

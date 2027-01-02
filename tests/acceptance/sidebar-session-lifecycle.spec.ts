import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createPinia, setActivePinia } from "pinia";
import { defineComponent, nextTick } from "vue";
import { flushPromises, mount, type VueWrapper } from "@vue/test-utils";
import HomeSessionSidebar from "@/components/HomeSessionSidebar.vue";
import { useRuntimeStore } from "@/stores/runtime";
import { useUpdateStore } from "@/stores/update";
import { DEFAULT_WORKSPACE_ID } from "@/lib/runtime/workspace-constants";
import type { SessionOverview } from "@/types/runtime";

const tauriMocks = vi.hoisted(() => ({
  mockSafeInvoke: vi.fn(),
  mockSafeListen: vi.fn(),
  mockIsTauriAvailable: vi.fn()
}));

vi.mock("@/lib/tauri", () => ({
  safeInvoke: tauriMocks.mockSafeInvoke,
  safeListen: tauriMocks.mockSafeListen,
  isTauriAvailable: tauriMocks.mockIsTauriAvailable
}));

const ScrollAreaStub = defineComponent({
  name: "ScrollArea",
  template: '<div class="scroll-area-stub"><slot /></div>'
});

class ResizeObserverStub {
  observe() {}
  unobserve() {}
  disconnect() {}
}

function makeSession(
  overrides: Partial<SessionOverview> & { conversationId: string }
): SessionOverview {
  return {
    title: `Session ${overrides.conversationId}`,
    summary: "",
    turnCount: 1,
    lastReferencedFile: null,
    updatedAtMs: 1000,
    workspaceId: DEFAULT_WORKSPACE_ID,
    ...overrides
  };
}

function makeUserMessage(id: string, content: string, createdAtMs = 1000) {
  return {
    id,
    role: "user" as const,
    content,
    createdAtMs,
    attachments: []
  };
}

function makeRuntimeView(
  conversationId: string,
  options: {
    title?: string;
    workspaceId?: string;
    updatedAtMs?: number;
    history?: Array<ReturnType<typeof makeUserMessage>>;
    turnCount?: number;
  } = {}
) {
  const history = options.history ?? [
    makeUserMessage(`msg-${conversationId}`, `Hello from ${conversationId}`, options.updatedAtMs ?? 5000)
  ];
  return {
    session: {
      conversationId,
      title: options.title ?? `Session ${conversationId}`,
      summary: "",
      workspaceId: options.workspaceId ?? DEFAULT_WORKSPACE_ID,
      history,
      attachmentAssets: [],
      turnTraceHistory: [],
      turnCount: options.turnCount ?? Math.max(1, history.length),
      lastReferencedFile: null,
      updatedAtMs: options.updatedAtMs ?? 5000
    },
    retrieved: null,
    checkpoint: null,
    submissionPlan: null,
    controlBoundaryEvidence: null
  };
}

function createDeferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("sidebar session lifecycle acceptance", () => {
  const mountedWrappers: VueWrapper[] = [];
  let runtimeStore: ReturnType<typeof useRuntimeStore>;

  function mountSidebar() {
    const wrapper = mount(HomeSessionSidebar, {
      props: {
        currentPage: "home",
        forceCollapsed: false
      },
      global: {
        stubs: {
          ScrollArea: ScrollAreaStub,
          teleport: true
        }
      },
      attachTo: document.body
    });
    mountedWrappers.push(wrapper);
    return wrapper;
  }

  beforeEach(() => {
    vi.clearAllMocks();
    window.localStorage.clear();
    vi.stubGlobal("ResizeObserver", ResizeObserverStub);
    vi.stubGlobal("requestAnimationFrame", (cb: FrameRequestCallback) =>
      setTimeout(() => cb(Date.now()), 0)
    );
    vi.spyOn(console, "info").mockImplementation(() => {});
    vi.spyOn(console, "warn").mockImplementation(() => {});

    setActivePinia(createPinia());
    runtimeStore = useRuntimeStore();

    vi.spyOn(useUpdateStore(), "initialize").mockResolvedValue(undefined);

    tauriMocks.mockIsTauriAvailable.mockReturnValue(true);
    tauriMocks.mockSafeListen.mockResolvedValue(() => {});
    tauriMocks.mockSafeInvoke.mockImplementation(
      async (command: string, args?: Record<string, unknown>) => {
        switch (command) {
          case "list_sessions":
            return [];
          case "load_session_runtime_view": {
            const conversationId =
              (typeof args?.conversationId === "string" && args.conversationId) ||
              (typeof args?.conversation_id === "string" && args.conversation_id) ||
              "unknown";
            return makeRuntimeView(conversationId);
          }
          case "resolve_graph_run_submission_plan":
            return null;
          case "start_graph_run_stream":
            return {
              runId: "run-1",
              controlBoundaryEvidence: null,
              runControlAuditSummary: null
            };
          case "delete_session":
            return [];
          default:
            return undefined;
        }
      }
    );
  });

  afterEach(() => {
    while (mountedWrappers.length > 0) {
      mountedWrappers.pop()?.unmount();
    }
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("C1-1: does not create a sidebar tab on a new unstarted session", async () => {
    runtimeStore.$patch({
      sessionId: "old-1",
      sessionWorkspaceId: DEFAULT_WORKSPACE_ID,
      phase: "ready",
      messages: [makeUserMessage("m-old-1", "existing message", 20_000)],
      sessionList: [
        makeSession({ conversationId: "old-1", title: "Old 1", updatedAtMs: 20_000 }),
        makeSession({ conversationId: "old-2", title: "Old 2", updatedAtMs: 10_000 })
      ]
    });

    await runtimeStore.createSession();
    const blankSessionId = runtimeStore.sessionId;

    expect(blankSessionId).not.toBe("old-1");
    expect(runtimeStore.messages.length).toBe(0);
    expect(runtimeStore.phase).toBe("idle");
    expect(
      runtimeStore.sessionList.some((s) => s.conversationId === blankSessionId)
    ).toBe(false);
    expect(runtimeStore.sessionList.some((s) => s.title === "新对话")).toBe(false);
    expect(runtimeStore.sessionList.some((s) => s.updatedAtMs === 0)).toBe(false);

    const wrapper = mountSidebar();
    await flushPromises();
    await nextTick();

    expect(
      wrapper.find(`[data-testid="session-switch-${blankSessionId}"]`).exists()
    ).toBe(false);
    const flatRows = wrapper.findAll('[data-testid="flat-zone-session-row"]');
    expect(flatRows).toHaveLength(2);
    expect(wrapper.find('[data-testid="session-switch-old-1"]').exists()).toBe(true);
    expect(wrapper.find('[data-testid="session-switch-old-2"]').exists()).toBe(true);

    runtimeStore.enterFreshSession("ws-a");
    await flushPromises();
    await nextTick();

    const freshWorkspaceSessionId = runtimeStore.sessionId;
    expect(runtimeStore.sessionWorkspaceId).toBe("ws-a");
    expect(
      runtimeStore.sessionList.some((s) => s.conversationId === freshWorkspaceSessionId)
    ).toBe(false);
    expect(
      wrapper.find(`[data-testid="session-switch-${freshWorkspaceSessionId}"]`).exists()
    ).toBe(false);
  });

  it("C1-2: creates a sidebar tab only when a new session starts submitting", async () => {
    runtimeStore.$patch({
      workspaceList: [{ id: "ws-a", name: "Workspace A" }],
      workspaceListLoaded: true
    });
    await runtimeStore.createSession("ws-a");
    const newSessionId = runtimeStore.sessionId;

    runtimeStore.draftMessage = "帮我排查侧边栏列表问题";
    await runtimeStore.submitTurn();

    expect(runtimeStore.isSubmitting).toBe(true);
    expect(runtimeStore.activeTurnId).not.toBeNull();

    const entry = runtimeStore.sessionList.find(
      (s) => s.conversationId === newSessionId
    );
    expect(entry).toBeDefined();
    expect(entry!.updatedAtMs).toBeGreaterThan(0);
    expect(entry!.turnCount).toBeGreaterThanOrEqual(1);
    expect(entry!.workspaceId).toBe("ws-a");
    expect(entry!.title).toContain("帮我排查侧边栏列表问题");

    const wrapper = mountSidebar();
    await flushPromises();
    await nextTick();

    const wsRows = wrapper.findAll('[data-testid^="workspace-session-row-ws-a-"]');
    expect(wsRows.length).toBeGreaterThanOrEqual(1);
    expect(
      wsRows[0].find(`[data-testid="session-switch-${newSessionId}"]`).exists()
    ).toBe(true);
  });

  it("C1-3: leaves no ghost row when abandoning an unstarted new session", async () => {
    runtimeStore.$patch({
      sessionId: "old-1",
      sessionWorkspaceId: DEFAULT_WORKSPACE_ID,
      phase: "ready",
      messages: [makeUserMessage("m-old-1", "existing message", 20_000)],
      sessionList: [
        makeSession({ conversationId: "old-1", title: "Old 1", updatedAtMs: 20_000 }),
        makeSession({ conversationId: "old-2", title: "Old 2", updatedAtMs: 10_000 })
      ]
    });

    await runtimeStore.createSession();
    await runtimeStore.switchSession("old-2");

    expect(runtimeStore.sessionList.some((s) => s.updatedAtMs === 0)).toBe(false);
    expect(runtimeStore.sessionList.some((s) => s.title === "新对话")).toBe(false);
  });

  it("C2-1: keeps a running new session visible in top 5 when switching away", async () => {
    const olderSessions = Array.from({ length: 7 }, (_, i) =>
      makeSession({
        conversationId: `f${i + 1}`,
        title: `Flat ${i + 1}`,
        updatedAtMs: 10_000 + i
      })
    );

    runtimeStore.$patch({
      sessionId: "f1",
      sessionWorkspaceId: DEFAULT_WORKSPACE_ID,
      phase: "ready",
      messages: [makeUserMessage("m-f1", "existing flat message", 10_000)],
      sessionList: olderSessions
    });

    await runtimeStore.createSession();
    runtimeStore.draftMessage = "长任务进行中";
    await runtimeStore.submitTurn();

    const runningId = runtimeStore.sessionId;
    await runtimeStore.switchSession("f2");

    expect(runningId in runtimeStore.runningSessionMap).toBe(true);

    const wrapper = mountSidebar();
    await flushPromises();
    await nextTick();

    const flatRows = wrapper.findAll('[data-testid="flat-zone-session-row"]');
    expect(flatRows).toHaveLength(5);
    expect(
      wrapper.find(`[data-testid="session-switch-${runningId}"]`).exists()
    ).toBe(true);
    expect(
      flatRows[0].find(`[data-testid="session-switch-${runningId}"]`).exists()
    ).toBe(true);
  });

  it("C2-2: loadSessionCatalog preserves active and background running sessions without demoting updatedAtMs", async () => {
    runtimeStore.$patch({
      sessionId: "active-run",
      sessionWorkspaceId: DEFAULT_WORKSPACE_ID,
      isSubmitting: true,
      activeTurnId: "turn-active",
      phase: "streaming",
      messages: [makeUserMessage("m-active", "active running msg", 50_000)],
      runningSessionMap: {
        "bg-run": {
          sessionId: "bg-run",
          activeTurnId: "turn-bg",
          isSubmitting: true,
          phase: "streaming",
          messages: [makeUserMessage("m-bg", "bg running msg", 49_000)]
        } as unknown as (typeof runtimeStore.runningSessionMap)[string]
      },
      sessionList: [
        makeSession({
          conversationId: "active-run",
          title: "Active Run",
          updatedAtMs: 50_000
        }),
        makeSession({
          conversationId: "bg-run",
          title: "Background Run",
          updatedAtMs: 49_000
        })
      ]
    });

    tauriMocks.mockSafeInvoke.mockImplementation(async (command: string) => {
      if (command === "list_sessions") {
        return [
          makeSession({
            conversationId: "old-1",
            title: "Old 1",
            updatedAtMs: 20_000
          }),
          makeSession({
            conversationId: "bg-run",
            title: "Background Run",
            updatedAtMs: 10_000
          })
        ];
      }
      return undefined;
    });

    await runtimeStore.loadSessionCatalog();

    const activeEntry = runtimeStore.sessionList.find(
      (s) => s.conversationId === "active-run"
    );
    const bgEntry = runtimeStore.sessionList.find(
      (s) => s.conversationId === "bg-run"
    );
    const oldEntry = runtimeStore.sessionList.find(
      (s) => s.conversationId === "old-1"
    );

    expect(activeEntry).toBeDefined();
    expect(activeEntry!.updatedAtMs).toBeGreaterThanOrEqual(50_000);
    expect(bgEntry).toBeDefined();
    expect(bgEntry!.updatedAtMs).toBeGreaterThanOrEqual(49_000);
    expect(oldEntry).toBeDefined();
  });

  it("C2-3: stale out-of-order loadSessionCatalog response cannot overwrite newer catalog", async () => {
    const p1 = createDeferred<SessionOverview[]>();
    const p2 = createDeferred<SessionOverview[]>();
    let callCount = 0;

    tauriMocks.mockSafeInvoke.mockImplementation((command: string) => {
      if (command === "list_sessions") {
        callCount += 1;
        return callCount === 1 ? p1.promise : p2.promise;
      }
      return Promise.resolve(undefined);
    });

    const req1 = runtimeStore.loadSessionCatalog();
    const req2 = runtimeStore.loadSessionCatalog();

    p2.resolve([
      makeSession({
        conversationId: "newer-session",
        title: "Newer",
        updatedAtMs: 30_000
      })
    ]);
    await req2;

    p1.resolve([
      makeSession({
        conversationId: "stale-old-session",
        title: "Stale Old",
        updatedAtMs: 10_000
      })
    ]);
    await req1;

    expect(runtimeStore.sessionList.map((s) => s.conversationId)).toEqual([
      "newer-session"
    ]);
  });

  it("C2-4: deleting another session does not kick out an active newly started session", async () => {
    runtimeStore.$patch({
      sessionId: "new-started",
      sessionWorkspaceId: DEFAULT_WORKSPACE_ID,
      phase: "ready",
      messages: [makeUserMessage("m-new", "new started msg", 50_000)],
      sessionList: [
        makeSession({
          conversationId: "new-started",
          title: "New Started",
          updatedAtMs: 50_000
        }),
        makeSession({
          conversationId: "old-del",
          title: "Old Delete Target",
          updatedAtMs: 10_000
        })
      ]
    });

    tauriMocks.mockSafeInvoke.mockImplementation(async (command: string) => {
      if (command === "delete_session") {
        return [];
      }
      return undefined;
    });

    await runtimeStore.deleteSession("old-del");

    expect(runtimeStore.sessionId).toBe("new-started");
    expect(
      runtimeStore.sessionList.some((s) => s.conversationId === "new-started")
    ).toBe(true);
    expect(
      runtimeStore.sessionList.some((s) => s.conversationId === "old-del")
    ).toBe(false);
  });

  it("C2-5: continuing an older session past rank 5 bumps it to top and keeps it visible after turn ends", async () => {
    const sessions = [
      makeSession({ conversationId: "f1", title: "Flat 1", updatedAtMs: 7000 }),
      makeSession({ conversationId: "f2", title: "Flat 2", updatedAtMs: 6000 }),
      makeSession({ conversationId: "f3", title: "Flat 3", updatedAtMs: 5000 }),
      makeSession({ conversationId: "f4", title: "Flat 4", updatedAtMs: 4000 }),
      makeSession({ conversationId: "f5", title: "Flat 5", updatedAtMs: 3000 }),
      makeSession({ conversationId: "f6", title: "Flat 6", updatedAtMs: 2000 }),
      makeSession({ conversationId: "f7", title: "Flat 7", updatedAtMs: 1000 })
    ];

    runtimeStore.$patch({
      sessionId: "f7",
      sessionWorkspaceId: DEFAULT_WORKSPACE_ID,
      phase: "ready",
      messages: [makeUserMessage("m-f7", "initial f7 prompt", 1000)],
      sessionList: sessions
    });

    runtimeStore.draftMessage = "继续处理旧会话";
    await runtimeStore.submitTurn();

    const bumped = runtimeStore.sessionList.find((s) => s.conversationId === "f7");
    expect(bumped).toBeDefined();
    expect(bumped!.updatedAtMs).toBeGreaterThan(7000);

    runtimeStore.$patch({
      isSubmitting: false,
      activeTurnId: null,
      phase: "ready"
    });

    const wrapper = mountSidebar();
    await flushPromises();
    await nextTick();

    const flatRows = wrapper.findAll('[data-testid="flat-zone-session-row"]');
    expect(flatRows.length).toBeGreaterThan(0);
    expect(
      flatRows[0].find('[data-testid="session-switch-f7"]').exists()
    ).toBe(true);
  });

  it("C2-6: initializeSessions syncs sessionWorkspaceId from loaded session metadata", async () => {
    tauriMocks.mockSafeInvoke.mockImplementation(
      async (command: string, args?: Record<string, unknown>) => {
        if (command === "list_sessions") {
          return [
            makeSession({
              conversationId: "ws-sess-1",
              title: "Workspace Session 1",
              workspaceId: "ws-a",
              updatedAtMs: 9000
            })
          ];
        }
        if (command === "load_session_runtime_view") {
          const conversationId =
            (typeof args?.conversationId === "string" && args.conversationId) ||
            (typeof args?.conversation_id === "string" && args.conversation_id) ||
            "ws-sess-1";
          return makeRuntimeView(conversationId, {
            workspaceId: "ws-a",
            updatedAtMs: 9000,
            history: [makeUserMessage("m-ws-1", "workspace message", 9000)]
          });
        }
        return undefined;
      }
    );

    await runtimeStore.initializeSessions();

    expect(runtimeStore.sessionId).toBe("ws-sess-1");
    expect(runtimeStore.sessionWorkspaceId).toBe("ws-a");
  });
});

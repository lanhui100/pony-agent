import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { computed, defineComponent, h, nextTick, ref } from "vue";
import { createPinia, setActivePinia } from "pinia";
import { mount } from "@vue/test-utils";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useTimelineAutoScroll } from "@/lib/useTimelineAutoScroll";
import QueuedMessagesBubble from "@/components/chat/QueuedMessagesBubble.vue";
import WorkspaceTurnItem, {
  type AgentTurnEvent,
  type TurnBucket,
} from "@/components/chat/WorkspaceTurnItem.vue";
import type { ChatMessage, QueuedMessageItem } from "@/types/runtime";

type RafEntry = {
  id: number;
  cb: FrameRequestCallback;
};

function makeRect(top: number, height: number): DOMRect {
  return {
    x: 0,
    y: top,
    top,
    left: 0,
    right: 800,
    bottom: top + height,
    width: 800,
    height,
    toJSON: () => ({}),
  } as DOMRect;
}

function createRafHarness() {
  let nextId = 1;
  let nowMs = 1000;
  let queue: RafEntry[] = [];

  const perfSpy = vi.spyOn(performance, "now").mockImplementation(() => nowMs);
  const rafSpy = vi.spyOn(window, "requestAnimationFrame").mockImplementation((cb) => {
    const id = nextId++;
    queue.push({ id, cb });
    return id;
  });
  const cafSpy = vi.spyOn(window, "cancelAnimationFrame").mockImplementation((id) => {
    queue = queue.filter((entry) => entry.id !== id);
  });

  function stepFrame(deltaMs = 16) {
    nowMs += deltaMs;
    const batch = queue.splice(0, queue.length);
    for (const entry of batch) {
      entry.cb(nowMs);
    }
    return batch.length;
  }

  function flushFrames(maxFrames = 60, deltaMs = 16) {
    let executed = 0;
    while (queue.length > 0 && executed < maxFrames) {
      stepFrame(deltaMs);
      executed += 1;
    }
    return executed;
  }

  function pendingCount() {
    return queue.length;
  }

  function restore() {
    perfSpy.mockRestore();
    rafSpy.mockRestore();
    cafSpy.mockRestore();
  }

  return { stepFrame, flushFrames, pendingCount, restore };
}

function createResizeObserverMock() {
  const callbacks: ResizeObserverCallback[] = [];

  class MockResizeObserver {
    constructor(callback: ResizeObserverCallback) {
      callbacks.push(callback);
    }
    observe() {}
    unobserve() {}
    disconnect() {}
  }

  vi.stubGlobal("ResizeObserver", MockResizeObserver);

  return {
    trigger() {
      for (const cb of callbacks) {
        cb([], {} as ResizeObserver);
      }
    },
  };
}

function mountAutoScrollHarness(initial?: {
  scrollTop?: number;
  scrollHeight?: number;
  clientHeight?: number;
  anchorBottom?: number;
  userTop?: number;
  composerTop?: number;
  latestRole?: "user" | "assistant" | "tool" | "system" | null;
  latestTurnSignature?: string;
  isSubmitting?: boolean;
}) {
  const initialScrollHeight = initial?.scrollHeight ?? 2000;
  const clientHeight = initial?.clientHeight ?? 600;
  // 先贴底挂载，避免 onMounted 的 handleTimelineViewportScroll 误判用户上滚而关闭 streamAutoFollowEnabled
  let scrollTop = Math.max(initialScrollHeight - clientHeight, 0);
  let scrollHeight = initialScrollHeight;
  let anchorBottom = initial?.anchorBottom ?? 1000;
  let userTop = initial?.userTop ?? 600;
  const composerTop = initial?.composerTop ?? 600;

  const scrollToCalls: Array<ScrollToOptions | undefined> = [];

  const viewportEl = document.createElement("div");
  Object.defineProperty(viewportEl, "scrollTop", {
    configurable: true,
    get: () => scrollTop,
    set: (value: number) => {
      scrollTop = value;
    },
  });
  Object.defineProperty(viewportEl, "scrollHeight", {
    configurable: true,
    get: () => scrollHeight,
  });
  Object.defineProperty(viewportEl, "clientHeight", {
    configurable: true,
    get: () => clientHeight,
  });
  viewportEl.getBoundingClientRect = () => makeRect(0, clientHeight);
  viewportEl.scrollTo = vi.fn((arg?: ScrollToOptions | number) => {
    const opts = typeof arg === "number" ? { top: arg } : arg;
    scrollToCalls.push(opts);
    if (opts && typeof opts.top === "number") {
      scrollTop = opts.top;
    }
  }) as HTMLElement["scrollTo"];

  const anchorEl = document.createElement("div");
  anchorEl.getBoundingClientRect = () => makeRect(anchorBottom - 10, 10);

  const composerEl = document.createElement("div");
  composerEl.getBoundingClientRect = () => makeRect(composerTop, 80);

  const contentColumnEl = document.createElement("div");
  const latestUserEl = document.createElement("div");
  latestUserEl.getBoundingClientRect = () => makeRect(userTop, 60);

  const latestAgentEl = document.createElement("div");
  latestAgentEl.getBoundingClientRect = () => makeRect(userTop + 80, 120);

  const timelineScrollAreaRef = ref<{ scrollToBottom: (b?: ScrollBehavior) => void; viewportEl: HTMLElement | null } | null>({
    viewportEl,
    scrollToBottom: () => {},
  });
  const scrollAnchorRef = ref<HTMLElement | null>(anchorEl);
  const composerShellRef = ref<HTMLElement | null>(composerEl);
  const workspaceContentColumnRef = ref<HTMLElement | null>(contentColumnEl);
  const isSubmitting = ref(initial?.isSubmitting ?? true);
  const roleRef = ref<"user" | "assistant" | "tool" | "system" | null>(initial?.latestRole ?? "user");
  const signatureRef = ref(initial?.latestTurnSignature ?? "turn-1");
  const layoutSigRef = ref("layout-1");

  let api!: ReturnType<typeof useTimelineAutoScroll>;
  const Host = defineComponent({
    setup() {
      api = useTimelineAutoScroll({
        timelineScrollAreaRef,
        scrollAnchorRef,
        composerShellRef,
        workspaceContentColumnRef,
        isSubmitting,
        latestMessageRole: computed(() => roleRef.value),
        latestTurnSignature: computed(() => signatureRef.value),
        latestVisibleTurnLayoutSignature: computed(() => layoutSigRef.value),
        getLatestUserMessageElement: () => latestUserEl,
        getLatestAgentMessageElement: () => latestAgentEl,
        showDebug: () => {},
        isDebugEnabled: () => false,
        updateFloatingUiPositions: () => {},
      });
      return () => h("div");
    },
  });

  const wrapper = mount(Host);

  return {
    wrapper,
    api,
    viewportEl,
    roleRef,
    signatureRef,
    isSubmitting,
    scrollToCalls,
    getScrollTop: () => scrollTop,
    setScrollTop: (v: number) => {
      scrollTop = v;
    },
    setScrollHeight: (v: number) => {
      scrollHeight = v;
    },
    setAnchorBottom: (v: number) => {
      anchorBottom = v;
    },
    setUserTop: (v: number) => {
      userTop = v;
    },
    clearScrollToCalls: () => {
      scrollToCalls.length = 0;
    },
    async resetForScenario(opts: {
      scrollTop: number;
      scrollHeight?: number;
      anchorBottom?: number;
      userTop?: number;
    }) {
      // 清空 onMounted 触发的初始 auto 滚动并恢复跟随意图
      await nextTick();
      raf.flushFrames();
      if (opts.scrollHeight !== undefined) {
        scrollHeight = opts.scrollHeight;
      }
      scrollTop = opts.scrollTop;
      if (opts.anchorBottom !== undefined) {
        anchorBottom = opts.anchorBottom;
      }
      if (opts.userTop !== undefined) {
        userTop = opts.userTop;
      }
      scrollToCalls.length = 0;
      api.setAutoFollowEnabled();
      expect(api.streamAutoFollowEnabled.value).toBe(true);
    },
  };
}

function readRepoSource(relativePath: string): string {
  return readFileSync(resolve(process.cwd(), relativePath), "utf-8");
}

function createChatMessage(overrides: Partial<ChatMessage>): ChatMessage {
  return {
    id: overrides.id ?? "m-1",
    role: overrides.role ?? "assistant",
    content: overrides.content ?? "",
    createdAt: overrides.createdAt ?? 1000,
    status: overrides.status ?? "done",
    ...overrides,
  } as ChatMessage;
}

let raf: ReturnType<typeof createRafHarness>;

describe("Timeline Smooth Message Motion Acceptance", () => {
  let resizeObserver: ReturnType<typeof createResizeObserverMock>;

  beforeEach(() => {
    raf = createRafHarness();
    resizeObserver = createResizeObserverMock();
    vi.stubGlobal("matchMedia", () => ({
      matches: false,
      addEventListener: () => {},
      removeEventListener: () => {},
    }));
  });

  afterEach(() => {
    raf.restore();
    vi.unstubAllGlobals();
  });

  it("T1: first rAF after smooth scroll request advances viewport.scrollTop immediately (no 2-frame gap)", async () => {
    const h = mountAutoScrollHarness({
      scrollHeight: 2000,
      clientHeight: 600,
      userTop: 500, // latestUserTarget = 100 + 500 = 600 (distance = 500 > 96)
      anchorBottom: 1100,
      composerTop: 600,
      latestRole: "user",
    });
    await h.resetForScenario({
      scrollTop: 100,
      userTop: 500,
      anchorBottom: 1100,
    });

    const startTop = h.getScrollTop();
    h.api.handleMessageCountChange(2, 1);
    await nextTick();

    // 第 1 次 rAF 回调（now = start + 16）就必须推进 scrollTop，而不能停在 startTop 等第 2 帧
    const ran = raf.stepFrame(16);
    expect(ran).toBeGreaterThan(0);
    expect(h.getScrollTop()).toBeGreaterThan(startTop);

    h.wrapper.unmount();
  });

  it("T2: latest-user smooth scroll is not interrupted or cancelled by a subsequent assistant placeholder message", async () => {
    const h = mountAutoScrollHarness({
      scrollHeight: 2000,
      clientHeight: 600,
      userTop: 500, // latestUserTarget = 100 + 500 = 600
      anchorBottom: 950, // anchorTarget = 100 + (950 - 600) = 450 (<= 600)
      composerTop: 600,
      latestRole: "user",
      latestTurnSignature: "turn-2-user",
      isSubmitting: true,
    });
    await h.resetForScenario({
      scrollTop: 100,
      userTop: 500,
      anchorBottom: 950,
    });

    // 启动 latest-user 平滑滚动
    h.api.handleMessageCountChange(2, 1);
    await nextTick();
    raf.stepFrame(16);
    const midTopBeforePlaceholder = h.getScrollTop();
    expect(midTopBeforePlaceholder).toBeGreaterThanOrEqual(100);
    expect(midTopBeforePlaceholder).toBeLessThan(600);

    // 紧接着 assistant 占位消息出现（anchorTarget <= 600）
    h.roleRef.value = "assistant";
    h.signatureRef.value = "turn-2-assistant";
    h.api.handleLatestTurnSignatureChange("turn-2-assistant", "turn-2-user");
    await nextTick();

    // 推进剩余帧，验证没有触发 auto 硬跳，且平滑推进至 >= 600（不被 cancelScrollLerp 截断或回退）
    const samples: number[] = [midTopBeforePlaceholder];
    for (let i = 0; i < 40 && raf.pendingCount() > 0; i += 1) {
      raf.stepFrame(16);
      samples.push(h.getScrollTop());
    }

    const autoJumps = h.scrollToCalls.filter((call) => call?.behavior === "auto");
    expect(autoJumps).toHaveLength(0);
    for (let i = 1; i < samples.length; i += 1) {
      expect(samples[i]).toBeGreaterThanOrEqual(samples[i - 1]);
    }
    expect(h.getScrollTop()).toBeGreaterThanOrEqual(598);

    h.wrapper.unmount();
  });

  it("T3(a): handleMarkdownRenderComplete with large streaming delta (240px > 96px) does not snap with behavior:'auto'", async () => {
    const h = mountAutoScrollHarness({
      scrollHeight: 2000,
      clientHeight: 600,
      anchorBottom: 840, // targetTop = 100 + (840 - 600) = 340, distance = 240px > 96px
      composerTop: 600,
      latestRole: "assistant",
      isSubmitting: true,
    });
    await h.resetForScenario({
      scrollTop: 100,
      anchorBottom: 840,
    });

    h.api.handleMarkdownRenderComplete({ contentLength: 240, streaming: true });
    await nextTick();
    raf.stepFrame(16);

    const autoJumps = h.scrollToCalls.filter((call) => call?.behavior === "auto");
    expect(autoJumps).toHaveLength(0);

    // 必须通过 rAF 平滑推进而不是瞬跳到 340
    expect(h.getScrollTop()).toBeGreaterThan(100);
    expect(h.getScrollTop()).toBeLessThan(340);

    raf.flushFrames(60, 16);
    expect(h.getScrollTop()).toBeCloseTo(340, 0);

    h.wrapper.unmount();
  });

  it("T3(b): handleMarkdownRenderComplete with small streaming delta (48px <= 96px) preserves same-frame compensation", async () => {
    const h = mountAutoScrollHarness({
      scrollHeight: 2000,
      clientHeight: 600,
      anchorBottom: 648, // targetTop = 100 + (648 - 600) = 148, distance = 48px
      composerTop: 600,
      latestRole: "assistant",
      isSubmitting: true,
    });
    await h.resetForScenario({
      scrollTop: 100,
      anchorBottom: 648,
    });

    h.api.handleMarkdownRenderComplete({ contentLength: 48, streaming: true });
    await nextTick();

    // 不推进任何 rAF，微任务阶段就应已完成同帧补偿（AC-2）
    expect(h.getScrollTop()).toBe(148);
    expect(h.scrollToCalls).toHaveLength(0);

    h.wrapper.unmount();
  });

  it("T4: continuous content growth across 4 restarts converges smoothly without behavior:'auto' hard jump", async () => {
    const h = mountAutoScrollHarness({
      scrollHeight: 2000,
      clientHeight: 600,
      anchorBottom: 780,
      composerTop: 600,
      latestRole: "assistant",
      isSubmitting: false,
    });
    let currentAnchorBottom = 780;
    let currentScrollHeight = 2000;
    await h.resetForScenario({
      scrollTop: 100,
      scrollHeight: currentScrollHeight,
      anchorBottom: currentAnchorBottom,
    });

    // 触发 compensation rAF 循环
    resizeObserver.trigger();

    // 连续 4 次拉大 scrollHeight / anchorBottom 并推进完整时间片
    for (let step = 0; step < 4; step += 1) {
      raf.stepFrame(16);
      currentScrollHeight += 180;
      currentAnchorBottom += 180;
      h.setScrollHeight(currentScrollHeight);
      h.setAnchorBottom(currentAnchorBottom);
      raf.stepFrame(200);
    }

    raf.flushFrames(80, 16);

    const autoJumps = h.scrollToCalls.filter((call) => call?.behavior === "auto");
    expect(autoJumps).toHaveLength(0);
    expect(h.getScrollTop()).toBeGreaterThan(100);

    h.wrapper.unmount();
  });

  it("T5: QueuedMessagesBubble keeps consistent style.position across collapsed/expanded and uses TransitionGroup", async () => {
    const messages: QueuedMessageItem[] = [
      { id: "msg-1", sessionId: "s1", content: "第一条排队消息", mode: "queue", createdAt: 1000 },
      { id: "msg-2", sessionId: "s1", content: "第二条排队消息", mode: "queue", createdAt: 2000 },
      { id: "msg-3", sessionId: "s1", content: "第三条插队消息", mode: "steer", createdAt: 3000 },
    ];

    const wrapper = mount(QueuedMessagesBubble, {
      props: { messages },
    });

    const getPositions = () =>
      messages.map((_, idx) => (wrapper.get(`[data-testid="queued-message-${idx}"]`).element as HTMLElement).style.position);

    const collapsedPositions = getPositions();

    const container = wrapper.get('[data-testid="queued-messages-container"]');
    await container.trigger("mouseenter");
    const expandedPositions = getPositions();

    // 折叠态与展开态下每个 queued-message-* 的 position 必须一致，不得 relative <-> absolute 硬切
    expect(expandedPositions).toEqual(collapsedPositions);

    // 保留 F2-1 ~ F2-4 交互契约
    expect(wrapper.find('[data-expanded="true"]').exists()).toBe(true);
    await wrapper.get('[data-testid="queue-steer-btn-0"]').trigger("click");
    expect(wrapper.emitted("steer")?.[0]).toEqual(["msg-1"]);
    await wrapper.get('[data-testid="queue-remove-btn-1"]').trigger("click");
    expect(wrapper.emitted("remove")?.[0]).toEqual(["msg-2"]);
    await container.trigger("mouseleave");
    expect(wrapper.find('[data-expanded="true"]').exists()).toBe(false);

    // 源码必须包含 <TransitionGroup
    const source = readRepoSource("src/components/chat/QueuedMessagesBubble.vue");
    expect(source).toMatch(/<TransitionGroup\b/);
  });

  it("T6: HomeWorkspace floats QueuedMessagesBubble without shifting content padding, and WorkspaceTurnItem reserves action slot during streaming", () => {
    const homeSource = readRepoSource("src/components/HomeWorkspace.vue");

    const bubbleIndex = homeSource.indexOf("<QueuedMessagesBubble");
    expect(bubbleIndex).toBeGreaterThan(-1);
    const bubbleContext = homeSource.slice(Math.max(0, bubbleIndex - 300), bubbleIndex + 260);
    // 排队气泡外层必须使用浮层定位（absolute 或 fixed）
    expect(bubbleContext).toMatch(/\b(absolute|fixed)\b/);

    // workspace-content-column 不得因 pendingQueuedMessages.length > 0 在 pt-14 与 pt-4 间切换
    const contentColumnMatch = homeSource.match(/data-testid="workspace-content-column"[^>]*>|<[^>]*data-testid="workspace-content-column"[^>]*>/);
    expect(contentColumnMatch).not.toBeNull();
    expect(homeSource).not.toMatch(/pendingQueuedMessages\.length\s*>\s*0\s*\?[^;\n]*pt-14/);
    expect(homeSource).not.toMatch(/pt-14[^;\n]*pendingQueuedMessages/);

    setActivePinia(createPinia());

    const makeTurnItem = (status: "pending" | "done") => {
      const assistant = createChatMessage({
        id: `a-${status}`,
        role: "assistant",
        content: "这是回复内容",
        status,
      });
      const turn: TurnBucket = {
        turnId: "turn-1",
        user: createChatMessage({ id: "u-1", role: "user", content: "你好", status: "done" }),
        assistant,
        tools: [],
        mergedTools: [],
      };
      const events: AgentTurnEvent[] = [
        {
          kind: "content",
          key: "content-1",
          order: 1,
          assistant,
          content: assistant.content,
          streaming: status === "pending",
        },
      ];

      return mount(WorkspaceTurnItem, {
        props: {
          turn,
          events,
          shouldShowAgentArticle: true,
          rollbackInFlight: false,
          confirmRollback: () => {},
          setUserMessageRef: () => {},
          setAgentMessageRef: () => {},
          handleMarkdownRenderComplete: () => {},
          shouldUseMarkdownAssistantRendering: () => false,
          shouldUseOptimizedAssistantStreaming: () => false,
          streamingReasoningStable: () => "",
          streamingReasoningFade: () => "",
          assistantDisplayedReasoningFadeStyle: () => ({}),
          assistantDisplayedReasoningFadeKey: () => 0,
        },
      });
    };

    const streamingWrapper = makeTurnItem("pending");
    expect(streamingWrapper.find('[data-testid="workspace-agent-actions-slot"]').exists()).toBe(true);
    expect(streamingWrapper.find('[data-testid="workspace-agent-actions"]').exists()).toBe(false);

    const doneWrapper = makeTurnItem("done");
    expect(doneWrapper.find('[data-testid="workspace-agent-actions-slot"]').exists()).toBe(true);
    expect(doneWrapper.find('[data-testid="workspace-agent-actions"]').exists()).toBe(true);
  });
});
